//! Dragging files out of a window, to any program that follows the XDND protocol:
//! <https://www.freedesktop.org/wiki/Specifications/XDND/>

use anyhow::{Context as _, Result};
use gpui_util::ResultExt as _;
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{
        self, Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, PropMode,
        SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Timestamp,
    },
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};

use super::{XcbAtoms, check_reply, get_reply};

const XDND_VERSION: u32 = 5;

/// Where the pointer is on the screen, and when.
#[derive(Clone, Copy)]
pub(crate) struct DragPosition {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) time: Timestamp,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DragState {
    Dragging,
    Ended,
}

pub(crate) struct ExternalDrag {
    pub(crate) source: xproto::Window,
    uri_list: Vec<u8>,
    target: Option<DropTarget>,
    dropped_at: Option<Timestamp>,
}

struct DropTarget {
    window: xproto::Window,
    version: u32,
    accepts: bool,
    awaits_status: bool,
    /// Moved here while waiting for the answer to the previous position.
    next_position: Option<DragPosition>,
}

impl ExternalDrag {
    pub(crate) fn start(
        connection: &XCBConnection,
        atoms: &XcbAtoms,
        source: xproto::Window,
        uri_list: Vec<u8>,
    ) -> Result<Self> {
        check_reply(
            || "Failed to own the drag and drop selection",
            connection.set_selection_owner(source, atoms.XdndSelection, x11rb::CURRENT_TIME),
        )?;
        Ok(Self {
            source,
            uri_list,
            target: None,
            dropped_at: None,
        })
    }

    pub(crate) fn is_dropped(&self) -> bool {
        self.dropped_at.is_some()
    }

    pub(crate) fn is_accepted(&self) -> bool {
        self.target.as_ref().is_some_and(|target| target.accepts)
    }

    pub(crate) fn pointer_moved(
        &mut self,
        connection: &XCBConnection,
        atoms: &XcbAtoms,
        root: xproto::Window,
        position: DragPosition,
    ) {
        let found = find_drop_target(connection, atoms, root)
            .log_err()
            .flatten();
        let window = found.map(|(window, _)| window);
        if self.target.as_ref().map(|target| target.window) != window {
            self.leave(connection, atoms);
            self.target = found.map(|(window, version)| DropTarget {
                window,
                version: version.min(XDND_VERSION),
                accepts: false,
                awaits_status: false,
                next_position: None,
            });
            if let Some(target) = &self.target {
                let data = [target.version << 24, atoms.TextUriList, 0, 0];
                self.send(connection, target.window, atoms.XdndEnter, data);
            }
        }
        self.send_position(connection, atoms, position);
    }

    pub(crate) fn status_received(
        &mut self,
        connection: &XCBConnection,
        atoms: &XcbAtoms,
        window: xproto::Window,
        accepts: bool,
    ) -> DragState {
        let Some(target) = self
            .target
            .as_mut()
            .filter(|target| target.window == window)
        else {
            return DragState::Dragging;
        };
        target.accepts = accepts;
        target.awaits_status = false;
        if let Some(position) = target.next_position.take() {
            self.send_position(connection, atoms, position);
            return DragState::Dragging;
        }
        match self.dropped_at {
            Some(time) => self.drop_files(connection, atoms, time),
            None => DragState::Dragging,
        }
    }

    pub(crate) fn button_released(
        &mut self,
        connection: &XCBConnection,
        atoms: &XcbAtoms,
        time: Timestamp,
    ) -> DragState {
        self.dropped_at = Some(time);
        match &self.target {
            // Only the answer tells whether the files can be dropped here.
            Some(target) if target.awaits_status => DragState::Dragging,
            _ => self.drop_files(connection, atoms, time),
        }
    }

    /// Tells the window under the pointer that there is nothing to drop anymore.
    pub(crate) fn leave(&mut self, connection: &XCBConnection, atoms: &XcbAtoms) {
        if let Some(target) = self.target.take() {
            self.send(connection, target.window, atoms.XdndLeave, [0; 4]);
        }
    }

    pub(crate) fn is_finished_by(&self, window: xproto::Window) -> bool {
        self.is_dropped()
            && self
                .target
                .as_ref()
                .is_some_and(|target| target.window == window)
    }

    pub(crate) fn send_files(
        &self,
        connection: &XCBConnection,
        atoms: &XcbAtoms,
        request: &SelectionRequestEvent,
    ) -> Result<()> {
        // Old programs leave the property out and mean the one named like the target.
        let property = if request.property == x11rb::NONE {
            request.target
        } else {
            request.property
        };
        let property = if request.target == atoms.TextUriList {
            check_reply(
                || "Failed to hand over the dragged files",
                connection.change_property8(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    atoms.TextUriList,
                    &self.uri_list,
                ),
            )?;
            property
        } else {
            x11rb::NONE
        };
        check_reply(
            || "Failed to answer the request for the dragged files",
            connection.send_event(
                false,
                request.requestor,
                EventMask::NO_EVENT,
                SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property,
                },
            ),
        )?;
        connection.flush().context("Failed to flush")
    }

    fn drop_files(
        &mut self,
        connection: &XCBConnection,
        atoms: &XcbAtoms,
        time: Timestamp,
    ) -> DragState {
        match &self.target {
            Some(target) if target.accepts => {
                self.send(connection, target.window, atoms.XdndDrop, [0, time, 0, 0]);
                DragState::Dragging
            }
            _ => {
                self.leave(connection, atoms);
                DragState::Ended
            }
        }
    }

    fn send_position(
        &mut self,
        connection: &XCBConnection,
        atoms: &XcbAtoms,
        position: DragPosition,
    ) {
        let Some(target) = self.target.as_mut() else {
            return;
        };
        if target.awaits_status {
            target.next_position = Some(position);
            return;
        }
        target.awaits_status = true;
        let window = target.window;
        let data = [
            0,
            pack_position(position.x, position.y),
            position.time,
            atoms.XdndActionCopy,
        ];
        self.send(connection, window, atoms.XdndPosition, data);
    }

    fn send(
        &self,
        connection: &XCBConnection,
        window: xproto::Window,
        message: Atom,
        [first, second, third, fourth]: [u32; 4],
    ) {
        let event = ClientMessageEvent::new(
            32,
            window,
            message,
            [self.source, first, second, third, fourth],
        );
        check_reply(
            || "Failed to send a drag and drop message",
            connection.send_event(false, window, EventMask::NO_EVENT, event),
        )
        .log_err();
        connection.flush().log_err();
    }
}

fn pack_position(x: i32, y: i32) -> u32 {
    ((x as u32 & 0xffff) << 16) | (y as u32 & 0xffff)
}

/// The window under the pointer that takes drops, and the version of the protocol it knows.
/// It can be anywhere below the frame that the window manager puts around a window.
fn find_drop_target(
    connection: &XCBConnection,
    atoms: &XcbAtoms,
    root: xproto::Window,
) -> Result<Option<(xproto::Window, u32)>> {
    let mut window = root;
    loop {
        window = get_reply(
            || "Failed to find the window under the pointer",
            connection.query_pointer(window),
        )?
        .child;
        if window == x11rb::NONE {
            return Ok(None);
        }
        let version = get_reply(
            || "Failed to read whether a window takes drops",
            connection.get_property(false, window, atoms.XdndAware, AtomEnum::ANY, 0, 1),
        )?
        .value32()
        .and_then(|mut version| version.next());
        if let Some(version) = version {
            return Ok(Some((window, version)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_positions_left_of_the_main_screen() {
        assert_eq!(pack_position(1, 2), 0x0001_0002);
        assert_eq!(pack_position(-1, 2), 0xffff_0002);
        assert_eq!(pack_position(2, -1), 0x0002_ffff);
    }
}
