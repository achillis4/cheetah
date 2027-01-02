//! Plays files WebKit can't, such as Theora, AVI or DivX, by running the user's FFmpeg from the
//! playhead and serving its output as fragmented MP4 to the player's Media Source Extensions.
//!
//! H.264, HEVC and AAC are copied; other video is encoded as H.264 with VideoToolbox and other
//! sound as AAC. The page reads FFmpeg's output only while it has less than half a minute
//! ahead, so FFmpeg waits on its pipe instead of running through the whole file.
#![allow(
    clippy::disallowed_methods,
    reason = "runs on background threads, where the page's requests wait for FFmpeg anyway"
)]

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
};

use anyhow::{Context as _, Result, bail, ensure};
use parking_lot::Mutex;

/// What a read waits for, unless FFmpeg finishes first: enough for the page to append in few
/// requests, and little enough that the first picture after a seek comes quickly.
const CHUNK_BYTES: usize = 256 << 10;

/// Where FFmpeg is usually installed; an app started from the Dock doesn't get the shell's
/// `PATH`.
const FFMPEG_DIRECTORIES: [&str; 3] = ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"];

/// The user's `ffmpeg` and `ffprobe`, if both are installed.
pub fn find_ffmpeg() -> Option<(PathBuf, PathBuf)> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(FFMPEG_DIRECTORIES.iter().map(PathBuf::from))
        .map(|directory| (directory.join("ffmpeg"), directory.join("ffprobe")))
        .find(|(ffmpeg, ffprobe)| ffmpeg.is_file() && ffprobe.is_file())
}

/// A file played through FFmpeg.
pub struct Transcoder {
    ffmpeg: PathBuf,
    path: PathBuf,
    /// In seconds.
    duration: f64,
    video: Option<VideoPlan>,
    copies_audio: Option<bool>,
    /// The FFmpeg that is writing the stream the page is reading.
    session: Mutex<Option<Session>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum VideoPlan {
    CopyAvc,
    CopyHevc,
    Encode,
}

struct Session {
    /// In milliseconds.
    start: u64,
    /// The number of the next chunk the page will ask for.
    next: u64,
    child: Child,
    output: ChildStdout,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Transcoder {
    /// Asks FFprobe what the file holds, or fails when FFmpeg can't read it.
    pub fn open(path: &Path, ffmpeg: &Path, ffprobe: &Path) -> Result<Self> {
        let output = Command::new(ffprobe)
            .args(["-v", "error", "-show_entries"])
            .arg("format=duration:stream=codec_type,codec_name,pix_fmt:stream_disposition=attached_pic")
            .args(["-of", "json"])
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .context("running ffprobe")?;
        ensure!(
            output.status.success(),
            "ffprobe can't read the file: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let probe: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let streams = probe["streams"].as_array().cloned().unwrap_or_default();
        let video = streams.iter().find(|stream| {
            stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1
        });
        let audio = streams
            .iter()
            .find(|stream| stream["codec_type"] == "audio");
        if video.is_none() && audio.is_none() {
            bail!("the file has no sound or picture");
        }
        let video = video.map(|stream| {
            let eight_bit_420 = stream["pix_fmt"] == "yuv420p" || stream["pix_fmt"] == "yuvj420p";
            match stream["codec_name"].as_str() {
                Some("h264") if eight_bit_420 => VideoPlan::CopyAvc,
                Some("hevc") if eight_bit_420 || stream["pix_fmt"] == "yuv420p10le" => {
                    VideoPlan::CopyHevc
                }
                _ => VideoPlan::Encode,
            }
        });
        let duration = probe["format"]["duration"]
            .as_str()
            .and_then(|duration| duration.parse().ok())
            .unwrap_or(0.0);
        Ok(Self {
            ffmpeg: ffmpeg.to_path_buf(),
            path: path.to_path_buf(),
            duration,
            video,
            copies_audio: audio.map(|stream| stream["codec_name"] == "aac"),
            session: Mutex::new(None),
        })
    }

    /// Answers the page's request for `path`: `index`, or `chunk/<start>/<number>` for the
    /// next part of the stream from `start` milliseconds.
    pub fn respond(&self, path: &str) -> Result<(Vec<u8>, &'static str)> {
        let parts = path.split('/').collect::<Vec<_>>();
        match parts.as_slice() {
            ["index"] => Ok((self.index().into_bytes(), "application/json")),
            ["chunk", start, number] => {
                let start = start.parse().context("a start time")?;
                let number = number.parse().context("a chunk number")?;
                Ok((self.chunk(start, number)?, "application/octet-stream"))
            }
            _ => bail!("no such part of the file: {path}"),
        }
    }

    fn index(&self) -> String {
        let video = match self.video {
            Some(VideoPlan::CopyHevc) => Some("hvc1.1.6.L153.B0"),
            Some(VideoPlan::CopyAvc | VideoPlan::Encode) => Some("avc1.640033"),
            None => None,
        };
        let audio = self.copies_audio.map(|_| "mp4a.40.2");
        let codecs = video.into_iter().chain(audio).collect::<Vec<_>>().join(",");
        let kind = if video.is_some() { "video" } else { "audio" };
        serde_json::json!({
            "mode": "transcode",
            "duration": self.duration,
            "type": format!("{kind}/mp4; codecs=\"{codecs}\""),
        })
        .to_string()
    }

    fn chunk(&self, start: u64, number: u64) -> Result<Vec<u8>> {
        let mut session = self.session.lock();
        if number == 0 {
            // Dropping the old session stops its FFmpeg.
            *session = None;
            *session = Some(self.start(start)?);
        }
        let current = session.as_mut().context("the stream was restarted")?;
        ensure!(
            current.start == start && current.next == number,
            "the stream was restarted"
        );
        let mut data = vec![0; CHUNK_BYTES];
        let mut filled = 0;
        while filled < data.len() {
            let read = current.output.read(&mut data[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        data.truncate(filled);
        current.next += 1;
        Ok(data)
    }

    fn start(&self, start: u64) -> Result<Session> {
        let mut command = Command::new(&self.ffmpeg);
        command
            .args(["-nostdin", "-loglevel", "error", "-copyts"])
            .args(["-hwaccel", "videotoolbox"])
            .args(["-ss", &format!("{:.3}", start as f64 / 1000.)])
            .arg("-i")
            .arg(&self.path)
            .args(["-map", "0:V:0?", "-map", "0:a:0?"]);
        match self.video {
            Some(VideoPlan::CopyAvc) => {
                command.args(["-c:v", "copy"]);
            }
            Some(VideoPlan::CopyHevc) => {
                command.args(["-c:v", "copy", "-tag:v", "hvc1"]);
            }
            Some(VideoPlan::Encode) => {
                // A keyframe every two seconds, so that a fragment is never long.
                command.args([
                    "-c:v",
                    "h264_videotoolbox",
                    "-allow_sw",
                    "1",
                    "-q:v",
                    "60",
                    "-force_key_frames",
                    "expr:gte(t,n_forced*2)",
                    "-pix_fmt",
                    "yuv420p",
                ]);
            }
            None => {}
        }
        match self.copies_audio {
            Some(true) => {
                command.args(["-c:a", "copy"]);
            }
            Some(false) => {
                command.args(["-c:a", "aac", "-b:a", "192k", "-ac", "2"]);
            }
            None => {}
        }
        // The file's own timestamps, so that the page needn't know where FFmpeg started: a
        // copied video starts at the keyframe before `start`.
        command
            .args(["-avoid_negative_ts", "disabled", "-f", "mp4"])
            .args([
                "-movflags",
                "frag_keyframe+empty_moov+default_base_moof+frag_discont",
            ])
            .args(["-frag_duration", "1000000", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().context("running ffmpeg")?;
        let output = child.stdout.take().context("ffmpeg has no output")?;
        Ok(Session {
            start,
            next: 0,
            child,
            output,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs FFmpeg, so it passes without checking anything where there is none.
    #[test]
    fn test_ffmpeg_streams_from_the_playhead() {
        let Some((ffmpeg, ffprobe)) = find_ffmpeg() else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("clip.avi");
        let status = Command::new(&ffmpeg)
            .args(["-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("testsrc=duration=6:size=320x240:rate=25")
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=duration=6",
                "-c:v",
                "mpeg4",
                "-c:a",
            ])
            .arg("libmp3lame")
            .arg(&file)
            .status()
            .unwrap();
        assert!(status.success());

        let transcoder = Transcoder::open(&file, &ffmpeg, &ffprobe).unwrap();
        assert_eq!(transcoder.video, Some(VideoPlan::Encode));
        assert_eq!(transcoder.copies_audio, Some(false));
        let index: serde_json::Value =
            serde_json::from_slice(&transcoder.respond("index").unwrap().0).unwrap();
        assert_eq!(index["mode"], "transcode");
        assert_eq!(index["type"], "video/mp4; codecs=\"avc1.640033,mp4a.40.2\"");
        assert!((index["duration"].as_f64().unwrap() - 6.0).abs() < 0.2);

        let first = transcoder.respond("chunk/3000/0").unwrap().0;
        assert_eq!(&first[4..8], b"ftyp");
        assert!(
            transcoder.respond("chunk/3000/5").is_err(),
            "chunks are read in order"
        );
        let mut total = first.len();
        for number in 1.. {
            let chunk = transcoder
                .respond(&format!("chunk/3000/{number}"))
                .unwrap()
                .0;
            if chunk.is_empty() {
                break;
            }
            total += chunk.len();
        }
        assert!(total > first.len() || first.len() < CHUNK_BYTES);
        assert!(
            Transcoder::open(&directory.path().join("missing.avi"), &ffmpeg, &ffprobe).is_err()
        );
    }
}
