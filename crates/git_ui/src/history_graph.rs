use std::{ops::Range, rc::Rc, sync::Arc};

use collections::{HashMap, HashSet};
use git::{
    Oid,
    repository::{Branch, InitialGraphCommitData},
};
use gpui::{App, Hsla, IntoElement, PathBuilder, Pixels, SharedString, Styled, point, px};
use smallvec::SmallVec;
use theme::ActiveTheme as _;

use crate::git_graph::{
    CommitEntry, GitGraph, GraphData, LEFT_PADDING, LINE_WIDTH, paint_commit_lines,
};

const LANE_WIDTH: Pixels = px(10.);
const GUTTER: Pixels = px(4.);
const MAX_LANES: usize = 6;
/// Used when no `<remote>/HEAD` ref is found.
const DEFAULT_BRANCH_NAMES: [&str; 2] = ["main", "master"];

/// Which commits the checked-out branch and its upstream don't share, by row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HistorySync {
    head_row: Option<usize>,
    /// The newest commit that is on both sides, once it has loaded.
    shared_row: Option<usize>,
    incoming: HashSet<usize>,
    outgoing: HashSet<usize>,
}

impl HistorySync {
    /// `upstream` is the short name git decorates commits with, such as `origin/main`.
    pub(crate) fn new(
        commits: &[Arc<InitialGraphCommitData>],
        head: Option<Oid>,
        upstream: Option<&str>,
    ) -> Self {
        const HEAD: u8 = 1;
        const UPSTREAM: u8 = 2;
        const BOTH: u8 = HEAD | UPSTREAM;

        let head_row = head.and_then(|head| commits.iter().position(|commit| commit.sha == head));
        let mut this = Self {
            head_row,
            ..Self::default()
        };
        let Some(head_row) = head_row else {
            return this;
        };
        let Some(upstream_row) = upstream.and_then(|upstream| {
            commits
                .iter()
                .position(|commit| commit.ref_names.iter().any(|name| name == upstream))
        }) else {
            return this;
        };

        let mut reached: HashMap<Oid, u8> = HashMap::default();
        *reached.entry(commits[head_row].sha).or_default() |= HEAD;
        *reached.entry(commits[upstream_row].sha).or_default() |= UPSTREAM;
        // Children always come before their parents, so by the time a commit is visited it is
        // known which sides reach it, and once no commit is left on one side only, none follow.
        let mut one_sided = reached.values().filter(|sides| **sides != BOTH).count();
        for (row, commit) in commits.iter().enumerate() {
            let Some(sides) = reached.remove(&commit.sha) else {
                continue;
            };
            match sides {
                HEAD => {
                    this.outgoing.insert(row);
                    one_sided -= 1;
                }
                UPSTREAM => {
                    this.incoming.insert(row);
                    one_sided -= 1;
                }
                _ => {
                    this.shared_row.get_or_insert(row);
                }
            }
            for parent in &commit.parents {
                let reached = reached.entry(*parent).or_default();
                let was_one_sided = *reached == HEAD || *reached == UPSTREAM;
                *reached |= sides;
                let is_one_sided = *reached != BOTH;
                match (was_one_sided, is_one_sided) {
                    (false, true) => one_sided += 1,
                    (true, false) => one_sided -= 1,
                    _ => {}
                }
            }
            if one_sided == 0 && this.shared_row.is_some() {
                break;
            }
        }
        this
    }

    pub(crate) fn is_head(&self, row: usize) -> bool {
        self.head_row.unwrap_or(0) == row
    }

    pub(crate) fn is_incoming(&self, row: usize) -> bool {
        self.incoming.contains(&row)
    }

    pub(crate) fn is_outgoing(&self, row: usize) -> bool {
        self.outgoing.contains(&row)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorRole {
    /// Commits the upstream has and the checked-out branch doesn't.
    Incoming,
    Head,
    /// The default branch the checked-out branch grew from.
    Base,
    /// The n-th merged branch, counting merges from the top.
    Merged(usize),
}

#[derive(Clone)]
pub(crate) struct GraphPalette {
    incoming: Hsla,
    head: Hsla,
    base: Hsla,
    merged: SmallVec<[Hsla; 8]>,
}

impl GraphPalette {
    pub(crate) fn new(cx: &App) -> Self {
        let theme = cx.theme();
        let head = theme.status().warning;
        let base = theme.status().info;
        let mut merged: SmallVec<[Hsla; 8]> = theme
            .accents()
            .0
            .iter()
            .copied()
            .filter(|color| *color != head && *color != base)
            .collect();
        if merged.is_empty() {
            merged.push(theme.status().created);
        }
        let incoming =
            if merged.len() > 1 { merged.pop() } else { None }.unwrap_or(theme.status().created);
        Self {
            incoming,
            head,
            base,
            merged,
        }
    }

    fn color(&self, role: ColorRole) -> Hsla {
        match role {
            ColorRole::Incoming => self.incoming,
            ColorRole::Head => self.head,
            ColorRole::Base => self.base,
            ColorRole::Merged(ix) => self.merged[ix % self.merged.len()],
        }
    }
}

/// A local branch and its remote copy on the same commit are one entry.
pub(crate) struct HistoryBranch {
    pub(crate) name: SharedString,
    short_name: SharedString,
    pub(crate) also_on_remote: bool,
}

pub(crate) struct HistoryGraph {
    graph: GraphData,
    current_branch: Option<String>,
    sync: Rc<HistorySync>,
    branch_list: Arc<[Branch]>,
    /// Like VS Code, each row's graph is only as wide as the lanes crossing that row, so
    /// side branches further down don't push every commit message away from the graph.
    row_widths: Vec<Pixels>,
    commit_roles: Vec<ColorRole>,
    line_roles: Vec<ColorRole>,
    /// Per row, the lines crossing it, including those that start or end there.
    lines_by_row: Vec<SmallVec<[u32; 4]>>,
    branches_by_row: Vec<Vec<HistoryBranch>>,
}

impl HistoryGraph {
    pub(crate) fn empty() -> Self {
        Self::new(&[], None, Rc::default(), Arc::from([]))
    }

    pub(crate) fn new(
        commits: &[Arc<InitialGraphCommitData>],
        current_branch: Option<&str>,
        sync: Rc<HistorySync>,
        branch_list: Arc<[Branch]>,
    ) -> Self {
        // Colors come from `roles` below, so the Git Graph's own color index is not needed.
        let mut graph = GraphData::new(1);
        graph.add_commits(commits);

        let remotes: HashSet<&str> = branch_list
            .iter()
            .filter_map(|branch| branch.ref_name.strip_prefix("refs/remotes/"))
            .filter_map(|name| name.split_once('/').map(|(remote, _)| remote))
            .collect();
        let branches_by_row: Vec<Vec<HistoryBranch>> = commits
            .iter()
            .map(|commit| branches(&commit.ref_names, &remotes))
            .collect();
        let first_parent_rows: Vec<bool> =
            graph.commits.iter().map(|entry| entry.lane == 0).collect();
        let base_row = base_row(
            commits,
            &branches_by_row,
            &first_parent_rows,
            current_branch,
            &sync,
        );

        let (commit_roles, line_roles) = roles(&graph, base_row, &sync);

        let mut lines_by_row: Vec<SmallVec<[u32; 4]>> = vec![SmallVec::new(); commits.len()];
        for (ix, line) in graph.lines.iter().enumerate() {
            let Range { start, end } = line.full_interval;
            for row in &mut lines_by_row[start..=end] {
                row.push(ix as u32);
            }
        }

        let row_widths = graph
            .commits
            .iter()
            .zip(&lines_by_row)
            .enumerate()
            .map(|(row, (entry, line_indices))| {
                let highest_lane = line_indices
                    .iter()
                    .filter_map(|&ix| graph.lines.get(ix as usize))
                    .flat_map(|line| {
                        let above = row
                            .checked_sub(1)
                            .map_or(line.column_below_row(row), |previous| {
                                line.column_below_row(previous)
                            });
                        [above, line.column_below_row(row)]
                    })
                    .fold(entry.lane, usize::max);
                Self::lanes_width((highest_lane + 1).min(MAX_LANES))
            })
            .collect();

        Self {
            graph,
            current_branch: current_branch.map(str::to_string),
            sync,
            branch_list,
            row_widths,
            commit_roles,
            line_roles,
            lines_by_row,
            branches_by_row,
        }
    }

    /// While loading, rebuilds only once the commit count doubles, so a long load stays linear.
    pub(crate) fn needs_rebuild(
        &self,
        commits: &[Arc<InitialGraphCommitData>],
        current_branch: Option<&str>,
        sync: &HistorySync,
        branch_list: &Arc<[Branch]>,
        is_loading: bool,
    ) -> bool {
        let shown = &self.graph.commits;
        let same_commit = |shown: Option<&Rc<CommitEntry>>,
                           commit: Option<&Arc<InitialGraphCommitData>>| {
            match (shown, commit) {
                (Some(shown), Some(commit)) => Arc::ptr_eq(&shown.data, commit),
                (None, None) => true,
                _ => false,
            }
        };
        let same_inputs = self.current_branch.as_deref() == current_branch
            && *self.sync == *sync
            && (Arc::ptr_eq(&self.branch_list, branch_list) || self.branch_list == *branch_list)
            && same_commit(shown.first(), commits.first());
        if !same_inputs || shown.len() > commits.len() {
            return true;
        }
        if shown.len() == commits.len() {
            return !same_commit(shown.last(), commits.last());
        }
        !is_loading || commits.len() >= shown.len() * 2
    }

    pub(crate) fn width(&self, row: usize) -> Pixels {
        self.row_widths
            .get(row)
            .copied()
            .unwrap_or(Self::lanes_width(1))
    }

    fn lanes_width(lanes: usize) -> Pixels {
        GUTTER + LANE_WIDTH * lanes as f32
    }

    pub(crate) fn entry(&self, row: usize) -> Option<&Rc<CommitEntry>> {
        self.graph.commits.get(row)
    }

    pub(crate) fn commit_color(&self, row: usize, palette: &GraphPalette) -> Option<Hsla> {
        self.commit_roles.get(row).map(|role| palette.color(*role))
    }

    pub(crate) fn branches(&self, row: usize) -> &[HistoryBranch] {
        self.branches_by_row.get(row).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn lane_center(lane: usize) -> Pixels {
        GUTTER + LANE_WIDTH * lane as f32 + LANE_WIDTH / 2.
    }

    /// Commits on clipped lanes keep a marker on the last visible lane.
    pub(crate) fn marker_center(lane: usize) -> Pixels {
        Self::lane_center(lane.min(MAX_LANES - 1))
    }

    /// With `below`, paints the lines continuing under row `row` instead of across it.
    pub(crate) fn render_lines(
        self: &Rc<Self>,
        row: usize,
        below: bool,
        palette: GraphPalette,
    ) -> impl IntoElement {
        let this = self.clone();
        gpui::canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let Some(indices) = this.lines_by_row.get(row) else {
                    return;
                };
                let color = |ix: usize| palette.color(this.line_roles[ix]);
                window.paint_layer(bounds, |window| {
                    if below {
                        for &ix in indices {
                            let ix = ix as usize;
                            let line = &this.graph.lines[ix];
                            if line.full_interval.end <= row {
                                continue;
                            }
                            let x = bounds.origin.x + Self::lane_center(line.column_below_row(row));
                            let mut builder = PathBuilder::stroke(LINE_WIDTH);
                            builder.move_to(point(x, bounds.origin.y));
                            builder.line_to(point(x, bounds.origin.y + bounds.size.height));
                            if let Ok(path) = builder.build() {
                                window.paint_path(path, color(ix));
                            }
                        }
                        return;
                    }
                    let lines = indices.iter().map(|&ix| {
                        let ix = ix as usize;
                        (this.graph.lines[ix].as_ref(), ix, color(ix))
                    });
                    // Start at the gutter instead of the Git Graph's padding.
                    let mut shifted = bounds;
                    shifted.origin.x += GUTTER - LEFT_PADDING;
                    paint_commit_lines(
                        shifted,
                        lines,
                        row,
                        bounds.size.height,
                        px(0.),
                        LANE_WIDTH,
                        window,
                    );
                });
            },
        )
        .size_full()
    }
}

fn branches(ref_names: &[SharedString], remotes: &HashSet<&str>) -> Vec<HistoryBranch> {
    let mut branches: Vec<HistoryBranch> = Vec::new();
    let mut remote_refs: Vec<(SharedString, SharedString)> = Vec::new();
    for name in ref_names {
        if name.starts_with("tag: ") || name.ends_with("/HEAD") {
            continue;
        }
        let Some(ref_name) = GitGraph::ref_name_from_decoration(name) else {
            continue;
        };
        let name = ref_name.as_ref();
        match name.split_once('/') {
            Some((remote, short)) if remotes.contains(remote) => {
                remote_refs.push((name.to_string().into(), short.to_string().into()));
            }
            _ => branches.push(HistoryBranch {
                name: name.to_string().into(),
                short_name: name.to_string().into(),
                also_on_remote: false,
            }),
        }
    }
    for (name, short_name) in remote_refs {
        match branches.iter_mut().find(|branch| branch.name == short_name) {
            Some(branch) => branch.also_on_remote = true,
            None => branches.push(HistoryBranch {
                name,
                short_name,
                also_on_remote: false,
            }),
        }
    }
    branches
}

/// Row where the checked-out branch's own commits end, or `commits.len()` if that's unknown.
fn base_row(
    commits: &[Arc<InitialGraphCommitData>],
    branches_by_row: &[Vec<HistoryBranch>],
    first_parent_rows: &[bool],
    current_branch: Option<&str>,
    sync: &HistorySync,
) -> usize {
    // Commits that are not pulled yet stand in for the shared commit they grew from.
    let is_candidate = |row: &usize| {
        first_parent_rows.get(*row).copied().unwrap_or(false) || sync.is_incoming(*row)
    };
    let remote_head = commits
        .iter()
        .position(|commit| commit.ref_names.iter().any(|name| name.ends_with("/HEAD")));
    let named_default = branches_by_row.iter().position(|branches| {
        branches
            .iter()
            .any(|branch| DEFAULT_BRANCH_NAMES.contains(&branch.short_name.as_ref()))
    });
    let default_row = match remote_head {
        Some(row) => Some(row).filter(is_candidate),
        None => named_default.filter(is_candidate),
    };
    let on_default_branch = match (default_row, current_branch) {
        (Some(row), Some(current)) => branches_by_row[row].iter().any(|branch| {
            branch.name.as_ref() == current
                || (sync.is_incoming(row) && branch.short_name.as_ref() == current)
        }),
        _ => false,
    };
    // The branch grew from the newest commit it shares with a default branch that moved on.
    let default_row = match default_row {
        Some(row) if sync.is_incoming(row) => sync.shared_row,
        row => row,
    };
    match default_row {
        Some(row) if !on_default_branch => row,
        _ => commits.len(),
    }
}

/// Lane 0 is the checked-out branch above `base_row` and the default branch below it.
fn roles(
    graph: &GraphData,
    base_row: usize,
    sync: &HistorySync,
) -> (Vec<ColorRole>, Vec<ColorRole>) {
    let main_role = |row: usize| {
        if sync.is_incoming(row) {
            ColorRole::Incoming
        } else if row < base_row {
            ColorRole::Head
        } else {
            ColorRole::Base
        }
    };
    let mut commit_roles: Vec<Option<ColorRole>> = graph
        .commits
        .iter()
        .enumerate()
        .map(|(row, entry)| (entry.lane == 0).then(|| main_role(row)))
        .collect();
    let mut line_roles: Vec<ColorRole> = vec![ColorRole::Base; graph.lines.len()];

    let mut order: Vec<usize> = (0..graph.lines.len()).collect();
    order.sort_by_key(|&ix| graph.lines[ix].full_interval.start);
    let mut merge_roles: HashMap<(usize, usize), ColorRole> = HashMap::default();
    for ix in order {
        let line = &graph.lines[ix];
        let Range { start, end } = line.full_interval;
        let role = if line.starts_with_merge() {
            let next = merge_roles.len();
            *merge_roles
                .entry((start, end))
                .or_insert(ColorRole::Merged(next))
        } else {
            commit_roles
                .get(start)
                .copied()
                .flatten()
                .unwrap_or_else(|| main_role(start))
        };
        line_roles[ix] = role;
        if let Some(slot @ None) = commit_roles.get_mut(end) {
            *slot = Some(role);
        }
    }

    let commit_roles = commit_roles
        .into_iter()
        .enumerate()
        .map(|(row, role)| role.unwrap_or_else(|| main_role(row)))
        .collect();
    (commit_roles, line_roles)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u8) -> Oid {
        Oid::from_bytes(&[n; 20]).unwrap()
    }

    /// Commits in list order; each is `(id, parent ids, ref names)`.
    fn commits(spec: &[(u8, &[u8], &[&str])]) -> Vec<Arc<InitialGraphCommitData>> {
        spec.iter()
            .map(|(id, parents, refs)| {
                Arc::new(InitialGraphCommitData {
                    sha: oid(*id),
                    parents: parents.iter().map(|parent| oid(*parent)).collect(),
                    ref_names: refs.iter().map(|name| name.to_string().into()).collect(),
                })
            })
            .collect()
    }

    fn names(branches: &[HistoryBranch]) -> Vec<(&str, bool)> {
        branches
            .iter()
            .map(|branch| (branch.name.as_ref(), branch.also_on_remote))
            .collect()
    }

    #[test]
    fn test_branches_tell_remotes_from_slashed_local_names() {
        let remotes = HashSet::from_iter(["origin"]);
        let refs: Vec<SharedString> = [
            "HEAD -> feature/foo",
            "origin/feature/foo",
            "origin/main",
            "backup/x",
            "tag: v1",
            "origin/HEAD",
        ]
        .into_iter()
        .map(Into::into)
        .collect();

        assert_eq!(
            names(&branches(&refs, &remotes)),
            [
                ("feature/foo", true),
                ("backup/x", false),
                ("origin/main", false)
            ]
        );
    }

    #[test]
    fn test_base_row_ignores_unrelated_branches_on_head() {
        let commits = commits(&[
            (1, &[2], &["HEAD -> topic", "tmp"]),
            (2, &[3], &[]),
            (3, &[], &["main"]),
        ]);
        let by_row: Vec<_> = commits
            .iter()
            .map(|commit| branches(&commit.ref_names, &HashSet::default()))
            .collect();

        assert_eq!(
            base_row(
                &commits,
                &by_row,
                &[true; 3],
                Some("topic"),
                &HistorySync::default()
            ),
            2
        );
    }

    #[test]
    fn test_base_row_on_default_branch_puts_everything_on_head() {
        let commits = commits(&[(1, &[2], &["HEAD -> main"]), (2, &[], &[])]);
        let by_row: Vec<_> = commits
            .iter()
            .map(|commit| branches(&commit.ref_names, &HashSet::default()))
            .collect();

        assert_eq!(
            base_row(
                &commits,
                &by_row,
                &[true; 2],
                Some("main"),
                &HistorySync::default()
            ),
            commits.len()
        );
    }

    #[test]
    fn test_default_branch_merged_into_head_is_not_its_base() {
        let commits = commits(&[
            (1, &[2, 3], &["HEAD -> topic"]),
            (2, &[4], &[]),
            (3, &[4], &["main"]),
            (4, &[], &[]),
        ]);
        let graph = HistoryGraph::new(&commits, Some("topic"), Rc::default(), Arc::from([]));

        assert!(
            graph
                .commit_roles
                .iter()
                .all(|role| *role != ColorRole::Base)
        );
    }

    #[test]
    fn test_rows_above_a_side_branch_only_take_one_lane() {
        let commits = commits(&[
            (1, &[2], &[]),
            (2, &[3], &[]),
            (3, &[4, 5], &[]),
            (4, &[6], &[]),
            (5, &[6], &[]),
            (6, &[], &[]),
        ]);
        let graph = HistoryGraph::new(&commits, None, Rc::default(), Arc::from([]));
        let one_lane = HistoryGraph::lanes_width(1);
        let two_lanes = HistoryGraph::lanes_width(2);

        assert_eq!(graph.width(0), one_lane);
        assert_eq!(graph.width(1), one_lane);
        assert_eq!(graph.width(3), two_lanes);
        assert_eq!(graph.width(4), two_lanes);
        assert_eq!(graph.width(5), two_lanes);
    }

    #[test]
    fn test_octopus_merge_colors_each_merged_branch() {
        let commits = commits(&[
            (1, &[2, 3, 4], &[]),
            (2, &[5], &[]),
            (3, &[5], &[]),
            (4, &[5], &[]),
            (5, &[], &[]),
        ]);
        let graph = HistoryGraph::new(&commits, None, Rc::default(), Arc::from([]));

        assert_ne!(graph.commit_roles[2], graph.commit_roles[3]);
    }

    #[test]
    fn test_merged_branch_keeps_the_role_of_its_own_merge() {
        // M1 merges A and M2 merges B, but A's commit sits below M2.
        let commits = commits(&[
            (1, &[2, 4], &[]),
            (2, &[3, 5], &[]),
            (3, &[6], &[]),
            (4, &[6], &[]),
            (5, &[6], &[]),
            (6, &[], &[]),
        ]);
        let graph = HistoryGraph::new(&commits, None, Rc::default(), Arc::from([]));

        assert_eq!(graph.commit_roles[3], ColorRole::Merged(0));
        assert_eq!(graph.commit_roles[4], ColorRole::Merged(1));
    }

    #[test]
    fn test_needs_rebuild_while_loading_waits_for_the_history_to_double() {
        let all = commits(&[
            (1, &[2], &[]),
            (2, &[3], &[]),
            (3, &[4], &[]),
            (4, &[5], &[]),
            (5, &[], &[]),
        ]);
        let branch_list: Arc<[Branch]> = Arc::from([]);
        let graph = HistoryGraph::new(&all[..2], Some("topic"), Rc::default(), branch_list.clone());
        let needs_rebuild = |commits: &[Arc<InitialGraphCommitData>], branch, is_loading| {
            graph.needs_rebuild(
                commits,
                branch,
                &HistorySync::default(),
                &branch_list,
                is_loading,
            )
        };

        assert!(!needs_rebuild(&all[..2], Some("topic"), true));
        assert!(!needs_rebuild(&all[..3], Some("topic"), true));
        assert!(needs_rebuild(&all[..4], Some("topic"), true));
        assert!(needs_rebuild(&all[..3], Some("topic"), false));
        assert!(needs_rebuild(&all[..2], Some("main"), true));
        let reloaded = commits(&[(1, &[2], &[]), (2, &[], &[])]);
        assert!(needs_rebuild(&reloaded, Some("topic"), true));
    }

    fn rows(rows: &HashSet<usize>) -> Vec<usize> {
        let mut rows: Vec<usize> = rows.iter().copied().collect();
        rows.sort_unstable();
        rows
    }

    #[test]
    fn test_diverged_branch_and_upstream_are_told_apart() {
        // Upstream's 1 and 3 interleave with the local 2 and 4; both sides grew from 5.
        let commits = commits(&[
            (1, &[3], &["origin/main", "origin/HEAD"]),
            (2, &[4], &["HEAD -> main"]),
            (3, &[5], &[]),
            (4, &[5], &[]),
            (5, &[6], &[]),
            (6, &[], &[]),
        ]);
        let sync = HistorySync::new(&commits, Some(oid(2)), Some("origin/main"));
        assert_eq!(rows(&sync.incoming), [0, 2]);
        assert_eq!(rows(&sync.outgoing), [1, 3]);
        assert_eq!(sync.shared_row, Some(4));
        assert!(sync.is_head(1));

        let graph = HistoryGraph::new(
            &commits,
            Some("main"),
            Rc::new(sync),
            Arc::from([Branch {
                is_head: false,
                ref_name: "refs/remotes/origin/main".into(),
                upstream: None,
                most_recent_commit: None,
            }]),
        );
        assert_eq!(
            graph.commit_roles,
            [
                ColorRole::Incoming,
                ColorRole::Head,
                ColorRole::Incoming,
                ColorRole::Head,
                ColorRole::Head,
                ColorRole::Head,
            ]
        );
    }

    #[test]
    fn test_branch_behind_the_default_branch_keeps_its_base() {
        let commits = commits(&[
            (1, &[3], &["origin/main", "origin/HEAD"]),
            (2, &[3], &["HEAD -> topic"]),
            (3, &[], &[]),
        ]);
        let sync = HistorySync::new(&commits, Some(oid(2)), Some("origin/main"));
        let graph = HistoryGraph::new(&commits, Some("topic"), Rc::new(sync), Arc::from([]));
        assert_eq!(
            graph.commit_roles,
            [ColorRole::Incoming, ColorRole::Head, ColorRole::Base]
        );
    }

    #[test]
    fn test_commits_merged_from_upstream_are_not_outgoing() {
        let commits = commits(&[
            (1, &[2, 3], &["HEAD -> main"]),
            (2, &[4], &[]),
            (3, &[4], &["origin/main"]),
            (4, &[], &[]),
        ]);
        let sync = HistorySync::new(&commits, Some(oid(1)), Some("origin/main"));
        assert_eq!(rows(&sync.outgoing), [0, 1]);
        assert!(sync.incoming.is_empty());
        assert_eq!(sync.shared_row, Some(2));
    }

    #[test]
    fn test_lines_by_row_lists_each_line_on_every_row_it_spans() {
        let commits = commits(&[
            (1, &[2, 3], &[]),
            (2, &[4], &[]),
            (3, &[4], &[]),
            (4, &[], &[]),
        ]);
        let graph = HistoryGraph::new(&commits, None, Rc::default(), Arc::from([]));

        for (ix, line) in graph.graph.lines.iter().enumerate() {
            for (row, lines) in graph.lines_by_row.iter().enumerate() {
                let spans = line.full_interval.start <= row && row <= line.full_interval.end;
                assert_eq!(lines.contains(&(ix as u32)), spans, "line {ix}, row {row}");
            }
        }
    }
}
