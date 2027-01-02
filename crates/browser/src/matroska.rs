//! Serves a Matroska or WebM file to a page as Media Source Extensions segments, a few seconds
//! at a time, from the keyframes its seek index lists.
//!
//! WebKit's own WebM player reads the whole file into memory, so seeking in a long file stalls
//! while it reads it again, and it doesn't play H.264 or HEVC in Matroska at all. Through MSE,
//! WebM tracks (VP8, VP9, AV1, Opus, Vorbis) are passed on as WebM clusters, and the others are
//! rewrapped as fragmented MP4, which AVFoundation plays. Nothing is decoded or encoded here.

use std::{
    fs::File,
    io::{Read as _, Seek as _, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};

const EBML: u32 = 0x1A45_DFA3;
const DOC_TYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2AD7B1;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const FLAG_ENABLED: u32 = 0xB9;
const FLAG_DEFAULT: u32 = 0x88;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const DEFAULT_DURATION: u32 = 0x23E383;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const CONTENT_ENCODING: u32 = 0x6240;
const CONTENT_COMPRESSION: u32 = 0x5034;
const CONTENT_COMP_ALGO: u32 = 0x4254;
const CONTENT_COMP_SETTINGS: u32 = 0x4255;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const REFERENCE_BLOCK: u32 = 0xFB;

/// Header stripping, the only content encoding that can be undone frame by frame.
const HEADER_STRIPPING: u64 = 3;

/// More than a segment can sensibly hold; a file that needs it is played the old way.
const MAX_SEGMENT_BYTES: u64 = 256 << 20;

/// The size that marks an element whose end its parent decides.
const UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Vp8,
    Vp9,
    Av1,
    Opus,
    Vorbis,
    Avc,
    Hevc,
    Aac,
    Ac3,
    Eac3,
    Mp3,
}

/// How a track reaches MSE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
    WebM,
    Mp4,
    /// MP3 frames as they are, placed on the timeline by the page.
    MpegAudio,
}

impl Codec {
    fn for_id(id: &str) -> Option<Self> {
        Some(match id {
            "V_VP8" => Self::Vp8,
            "V_VP9" => Self::Vp9,
            "V_AV1" => Self::Av1,
            "A_OPUS" => Self::Opus,
            "A_VORBIS" => Self::Vorbis,
            "V_MPEG4/ISO/AVC" => Self::Avc,
            "V_MPEGH/ISO/HEVC" => Self::Hevc,
            "A_AC3" => Self::Ac3,
            "A_EAC3" => Self::Eac3,
            "A_MPEG/L3" => Self::Mp3,
            id if id.starts_with("A_AAC") => Self::Aac,
            _ => return None,
        })
    }

    /// WebKit's MSE takes MP3 only as a bare stream, and the other codecs it doesn't take in
    /// WebM in MP4.
    fn container(self) -> Container {
        match self {
            Self::Vp8 | Self::Vp9 | Self::Av1 | Self::Opus | Self::Vorbis => Container::WebM,
            Self::Mp3 => Container::MpegAudio,
            Self::Avc | Self::Hevc | Self::Aac | Self::Ac3 | Self::Eac3 => Container::Mp4,
        }
    }

    fn is_webm(self) -> bool {
        self.container() == Container::WebM
    }
}

#[derive(Debug)]
struct Track {
    number: u64,
    is_video: bool,
    codec: Codec,
    codec_id: String,
    codec_private: Vec<u8>,
    /// In nanoseconds.
    default_duration: Option<u64>,
    width: u64,
    height: u64,
    sample_rate: f64,
    channels: u64,
    /// Bytes the muxer took off the front of every frame.
    stripped_header: Vec<u8>,
    /// The whole TrackEntry element, for a WebM initialization segment.
    entry: Vec<u8>,
}

/// Where a keyframe of the file is.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SegmentStart {
    /// In the file's ticks.
    time: i64,
    /// The offset in the file of the cluster the keyframe is in.
    cluster: u64,
}

/// A file indexed for streaming.
#[derive(Debug)]
pub struct Matroska {
    path: PathBuf,
    /// Nanoseconds in each of the file's ticks.
    tick: u64,
    /// In seconds.
    duration: f64,
    /// The Info element, for a WebM initialization segment.
    info: Vec<u8>,
    tracks: Vec<Track>,
    /// Whether the file has sound that none of `tracks` carries.
    silent: bool,
    starts: Vec<SegmentStart>,
    /// Where the segment's data ends.
    end: u64,
}

impl Matroska {
    /// Reads the file's headers and seek index, or fails when the file can't be streamed.
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let length = file.metadata()?.len();
        let (id, size, header) = read_header(&mut file, 0)?;
        ensure!(id == EBML, "not a Matroska file");
        let size = size.context("the EBML header has no size")?;
        let body = read_at(&mut file, header, size)?;
        let doc_type = elements(&body)
            .find_map(|element| match element {
                Ok(element) if element.id == DOC_TYPE => Some(string(element.body)),
                _ => None,
            })
            .unwrap_or_else(|| "matroska".into());
        ensure!(
            doc_type == "webm" || doc_type == "matroska",
            "not a Matroska file: {doc_type}"
        );

        let segment_offset = header + size;
        let (id, size, header) = read_header(&mut file, segment_offset)?;
        ensure!(id == SEGMENT, "the file has no segment");
        let data_start = segment_offset + header;
        let end = size.map_or(length, |size| (data_start + size).min(length));

        let mut info = None;
        let mut tracks = None;
        let mut cues = None;
        let mut cues_position = None;
        let mut offset = data_start;
        while offset < end && (info.is_none() || tracks.is_none() || cues.is_none()) {
            let (id, size, header) = read_header(&mut file, offset)?;
            let size = size.context("a top-level element has no size")?;
            match id {
                SEEK_HEAD => {
                    let body = read_at(&mut file, offset + header, size)?;
                    cues_position =
                        seek_position(&body, CUES)?.map(|position| data_start + position);
                }
                INFO => info = Some(read_at(&mut file, offset, header + size)?),
                TRACKS => tracks = Some(read_at(&mut file, offset + header, size)?),
                CUES => cues = Some(read_at(&mut file, offset + header, size)?),
                CLUSTER => {
                    if let Some(position) = cues_position.take()
                        && position > offset
                    {
                        offset = position;
                        continue;
                    }
                }
                _ => {}
            }
            offset += header + size;
        }
        let info = info.context("the file has no Info")?;
        let (tick, duration) = parse_info(&info)?;
        let (mut all_tracks, has_audio) = parse_tracks(&tracks.context("the file has no Tracks")?)?;
        let cues = cues.context("the file has no seek index")?;

        let video = take_track(&mut all_tracks, true);
        let audio = take_track(&mut all_tracks, false);
        ensure!(
            video.is_some() || !all_tracks.iter().any(|track| track.is_video),
            "the file's video can't be streamed"
        );
        let silent = has_audio && audio.is_none();
        let tracks = video.into_iter().chain(audio).collect::<Vec<_>>();
        let cue_track = tracks
            .first()
            .context("the file has no playable track")?
            .number;
        let starts = parse_cues(&cues, cue_track, data_start)?;
        ensure!(!starts.is_empty(), "the seek index lists no keyframes");
        let duration = duration.unwrap_or_else(|| {
            starts.last().map_or(0., |start| start.time as f64) * tick as f64 / 1e9
        });
        Ok(Self {
            path: path.to_path_buf(),
            tick,
            duration,
            info,
            tracks,
            silent,
            starts,
            end,
        })
    }

    /// Whether the file has sound that can't be streamed.
    pub fn is_silent(&self) -> bool {
        self.silent
    }

    /// Answers the page's request for `path`: `index`, `init/<track>` or
    /// `segment/<track>/<number>`.
    pub fn respond(&self, path: &str) -> Result<(Vec<u8>, &'static str)> {
        let parts = path.split('/').collect::<Vec<_>>();
        match parts.as_slice() {
            ["index"] => Ok((self.index().into_bytes(), "application/json")),
            ["init", track] => {
                let track = self.track(track)?;
                Ok((self.init(track)?, "application/octet-stream"))
            }
            ["segment", track, number] => {
                let track = self.track(track)?;
                let number = number.parse().context("a segment number")?;
                Ok((self.segment(track, number)?, "application/octet-stream"))
            }
            _ => bail!("no such part of the file: {path}"),
        }
    }

    fn track(&self, number: &str) -> Result<&Track> {
        let number = number.parse::<u64>().context("a track number")?;
        self.tracks
            .iter()
            .find(|track| track.number == number)
            .with_context(|| format!("no track {number}"))
    }

    fn seconds(&self, ticks: i64) -> f64 {
        ticks as f64 * self.tick as f64 / 1e9
    }

    fn index(&self) -> String {
        let tracks = self
            .tracks
            .iter()
            .map(|track| {
                serde_json::json!({
                    "id": track.number,
                    "type": mime_type(track),
                    "video": track.is_video,
                    "raw": track.codec.container() == Container::MpegAudio,
                })
            })
            .collect::<Vec<_>>();
        let starts = self
            .starts
            .iter()
            .map(|start| self.seconds(start.time))
            .collect::<Vec<_>>();
        serde_json::json!({
            "duration": self.duration,
            "segments": starts,
            "tracks": tracks,
            "silent": self.silent,
        })
        .to_string()
    }

    fn init(&self, track: &Track) -> Result<Vec<u8>> {
        match track.codec.container() {
            Container::WebM => return Ok(webm_init(&self.info, &track.entry)),
            Container::MpegAudio => return Ok(Vec::new()),
            Container::Mp4 => {}
        }
        let first_frame = match track.codec {
            Codec::Ac3 | Codec::Eac3 => self
                .blocks(0)?
                .into_iter()
                .filter(|block| block.track == track.number)
                .find_map(|block| block.frames(track).ok()?.into_iter().next()),
            _ => None,
        };
        mp4_init(track, self.timescale(), first_frame.as_deref())
    }

    /// The MP4 timescale: the file's own ticks when they are a whole fraction of a second.
    fn timescale(&self) -> u32 {
        if 1_000_000_000 % self.tick == 0 {
            u32::try_from(1_000_000_000 / self.tick).unwrap_or(90_000)
        } else {
            90_000
        }
    }

    fn mp4_time(&self, ticks: i64) -> i64 {
        let timescale = i128::from(self.timescale());
        let nanoseconds = i128::from(ticks) * i128::from(self.tick);
        (nanoseconds * timescale / 1_000_000_000) as i64
    }

    /// The blocks of the clusters from segment `number`'s keyframe to the next one's.
    fn blocks(&self, number: usize) -> Result<Vec<Block>> {
        let start = self
            .starts
            .get(number)
            .with_context(|| format!("no segment {number}"))?;
        let mut file = File::open(&self.path)?;
        let last_cluster = self.starts.get(number + 1).map(|next| next.cluster);
        let mut clusters = Vec::new();
        let mut offset = start.cluster;
        let mut total = 0;
        while offset < self.end {
            let (id, size, header) = read_header(&mut file, offset)?;
            if id != CLUSTER {
                break;
            }
            let size = size.context("a cluster has no size")?;
            total += header + size;
            ensure!(total <= MAX_SEGMENT_BYTES, "segment {number} is too large");
            clusters.push(read_at(&mut file, offset + header, size)?);
            if last_cluster.is_some_and(|last| offset >= last) {
                break;
            }
            offset += header + size;
        }
        let mut blocks = Vec::new();
        for cluster in clusters {
            parse_cluster(cluster, &mut blocks)?;
        }
        Ok(blocks)
    }

    fn segment(&self, track: &Track, number: usize) -> Result<Vec<u8>> {
        let start = self.starts[number.min(self.starts.len() - 1)].time;
        let next = self.starts.get(number + 1).map(|next| next.time);
        let blocks = self.blocks(number)?;
        let mut blocks = blocks
            .into_iter()
            .filter(|block| block.track == track.number)
            .collect::<Vec<_>>();
        if track.is_video {
            // From this keyframe to the next, in decoding order, so that frames the next
            // keyframe's pictures refer to go with it.
            let first = blocks
                .iter()
                .position(|block| block.keyframe && block.time >= start);
            let first = first.unwrap_or(blocks.len());
            let last = next
                .and_then(|next| {
                    blocks[first..]
                        .iter()
                        .position(|block| block.keyframe && block.time >= next)
                })
                .map_or(blocks.len(), |position| first + position);
            blocks.truncate(last);
            blocks.drain(..first);
        } else {
            let from = if number == 0 { i64::MIN } else { start };
            blocks.retain(|block| block.time >= from && next.is_none_or(|next| block.time < next));
        }
        match track.codec.container() {
            Container::WebM => Ok(webm_clusters(&blocks)),
            Container::Mp4 => self.mp4_fragment(track, number, &blocks, next),
            Container::MpegAudio => {
                // The time of the first frame, in seconds, then the frames.
                let first = blocks.first().map_or(start, |block| block.time);
                let mut output = self.seconds(first).to_be_bytes().to_vec();
                for block in &blocks {
                    for frame in block.frames(track)? {
                        output.extend_from_slice(&frame);
                    }
                }
                Ok(output)
            }
        }
    }

    fn mp4_fragment(
        &self,
        track: &Track,
        number: usize,
        blocks: &[Block],
        next: Option<i64>,
    ) -> Result<Vec<u8>> {
        let default_duration = track
            .default_duration
            .map(|duration| (duration / self.tick) as i64);
        let mut samples = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            let frames = block.frames(track)?;
            let count = frames.len() as i64;
            let step = default_duration.unwrap_or_else(|| {
                let following = blocks
                    .get(index + 1)
                    .map(|block| block.time)
                    .or(next)
                    .unwrap_or(block.time);
                ((following - block.time) / count.max(1)).max(0)
            });
            for (position, data) in frames.into_iter().enumerate() {
                samples.push(Sample {
                    time: block.time + step * position as i64,
                    keyframe: block.keyframe && position == 0,
                    data,
                });
            }
        }
        // Matroska stores presentation times in decoding order; the decoding times are those
        // same times sorted.
        let mut decode_times = samples.iter().map(|sample| sample.time).collect::<Vec<_>>();
        decode_times.sort_unstable();
        let fallback = default_duration.unwrap_or(0);
        let mut durations = decode_times
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect::<Vec<_>>();
        let last_duration = match (track.is_video, next, decode_times.last()) {
            (true, Some(next), Some(&last)) if next > last => next - last,
            _ => durations.last().copied().unwrap_or(fallback),
        };
        durations.push(last_duration);
        let base = decode_times.first().copied().unwrap_or(0).max(0);
        let fragment = Fragment {
            sequence: u32::try_from(number + 1).unwrap_or(u32::MAX),
            base_decode_time: self.mp4_time(base) as u64,
            samples: samples
                .iter()
                .zip(&decode_times)
                .zip(&durations)
                .map(|((sample, &decode_time), &duration)| FragmentSample {
                    duration: self.mp4_time(duration).max(0) as u32,
                    composition_offset: (self.mp4_time(sample.time) - self.mp4_time(decode_time))
                        as i32,
                    keyframe: !track.is_video || sample.keyframe,
                    data: &sample.data,
                })
                .collect(),
        };
        Ok(fragment.to_bytes())
    }
}

struct Sample {
    time: i64,
    keyframe: bool,
    data: Vec<u8>,
}

/// A SimpleBlock or BlockGroup of a cluster.
struct Block {
    track: u64,
    /// In the file's ticks.
    time: i64,
    keyframe: bool,
    /// The cluster the block is in.
    cluster: std::rc::Rc<Vec<u8>>,
    /// The whole element, in `cluster`.
    element: Range<usize>,
    /// The block's header and frames, in `cluster`.
    body: Range<usize>,
}

impl Block {
    /// Where the block's timestamp is, in its element.
    fn timestamp_offset(&self) -> usize {
        let mut position = self.body.start;
        let body = &self.cluster[..self.body.end];
        read_size(body, &mut position).ok();
        position - self.element.start
    }

    fn frames(&self, track: &Track) -> Result<Vec<Vec<u8>>> {
        let body = &self.cluster[self.body.clone()];
        let mut position = 0;
        read_size(body, &mut position)?;
        position += 2;
        let flags = *body.get(position).context("a block with no flags")?;
        position += 1;
        let data = |range: Range<usize>| -> Result<Vec<u8>> {
            let frame = body.get(range).context("a frame past the block's end")?;
            let mut data = Vec::with_capacity(track.stripped_header.len() + frame.len());
            data.extend_from_slice(&track.stripped_header);
            data.extend_from_slice(frame);
            Ok(data)
        };
        let lacing = (flags >> 1) & 3;
        if lacing == 0 {
            return Ok(vec![data(position..body.len())?]);
        }
        let count = usize::from(*body.get(position).context("a lace with no count")?) + 1;
        position += 1;
        let mut sizes = Vec::with_capacity(count);
        match lacing {
            // Xiph
            1 => {
                for _ in 1..count {
                    let mut size = 0;
                    loop {
                        let byte = *body.get(position).context("a cut-off lace")?;
                        position += 1;
                        size += usize::from(byte);
                        if byte != 255 {
                            break;
                        }
                    }
                    sizes.push(size);
                }
            }
            // EBML
            3 => {
                let first = read_size(body, &mut position)?.context("an unknown lace size")?;
                let mut size = usize::try_from(first)?;
                sizes.push(size);
                for _ in 2..count {
                    let start = position;
                    let raw = read_size(body, &mut position)?.context("an unknown lace size")?;
                    let length = position - start;
                    let bias = (1i64 << (7 * length - 1)) - 1;
                    let next = size as i64 + (raw as i64 - bias);
                    size = usize::try_from(next).context("a negative lace size")?;
                    sizes.push(size);
                }
            }
            // Fixed
            _ => {
                let remaining = body.len().saturating_sub(position);
                ensure!(remaining % count == 0, "uneven fixed lacing");
                sizes.resize(count - 1, remaining / count);
            }
        }
        let mut frames = Vec::with_capacity(count);
        for size in sizes {
            frames.push(data(position..position + size)?);
            position += size;
        }
        frames.push(data(position..body.len())?);
        Ok(frames)
    }
}

fn parse_cluster(cluster: Vec<u8>, blocks: &mut Vec<Block>) -> Result<()> {
    let cluster = std::rc::Rc::new(cluster);
    let mut timestamp = 0i64;
    let mut position = 0;
    while position < cluster.len() {
        let start = position;
        let id = read_id(&cluster, &mut position)?;
        let size = read_size(&cluster, &mut position)?.context("a cluster child has no size")?;
        let body = position..position + usize::try_from(size)?;
        ensure!(
            body.end <= cluster.len(),
            "a cluster child past the cluster's end"
        );
        position = body.end;
        match id {
            TIMESTAMP => timestamp = uint(&cluster[body]) as i64,
            SIMPLE_BLOCK => {
                let (track, relative, flags) = block_header(&cluster[body.clone()])?;
                blocks.push(Block {
                    track,
                    time: timestamp + i64::from(relative),
                    keyframe: flags & 0x80 != 0,
                    cluster: cluster.clone(),
                    element: start..body.end,
                    body,
                });
            }
            BLOCK_GROUP => {
                let mut block = None;
                let mut referenced = false;
                let mut child = body.start;
                while child < body.end {
                    let id = read_id(&cluster[..body.end], &mut child)?;
                    let size = read_size(&cluster[..body.end], &mut child)?
                        .context("a block group child has no size")?;
                    let range = child..child + usize::try_from(size)?;
                    child = range.end;
                    match id {
                        BLOCK => block = Some(range),
                        REFERENCE_BLOCK => referenced = true,
                        _ => {}
                    }
                }
                let block_body = block.context("a block group with no block")?;
                let (track, relative, _) = block_header(&cluster[block_body.clone()])?;
                blocks.push(Block {
                    track,
                    time: timestamp + i64::from(relative),
                    keyframe: !referenced,
                    cluster: cluster.clone(),
                    element: start..body.end,
                    body: block_body,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn block_header(body: &[u8]) -> Result<(u64, i16, u8)> {
    let mut position = 0;
    let track = read_size(body, &mut position)?.context("a block with no track")?;
    let bytes = body
        .get(position..position + 3)
        .context("a cut-off block header")?;
    Ok((track, i16::from_be_bytes([bytes[0], bytes[1]]), bytes[2]))
}

/// The blocks as WebM clusters, with timestamps relative to each cluster's.
fn webm_clusters(blocks: &[Block]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut index = 0;
    while index < blocks.len() {
        let base = blocks[index].time;
        let mut body = Vec::new();
        push_element(
            &mut body,
            TIMESTAMP,
            &base.max(0).to_be_bytes()[trim_uint(base.max(0) as u64)..],
        );
        while let Some(block) = blocks.get(index) {
            let Ok(relative) = i16::try_from(block.time - base) else {
                break;
            };
            let mut element = block.cluster[block.element.clone()].to_vec();
            let offset = block.timestamp_offset();
            element[offset..offset + 2].copy_from_slice(&relative.to_be_bytes());
            body.extend_from_slice(&element);
            index += 1;
        }
        push_element(&mut output, CLUSTER, &body);
    }
    output
}

fn trim_uint(value: u64) -> usize {
    (value.leading_zeros() as usize / 8).min(7)
}

fn webm_init(info: &[u8], entry: &[u8]) -> Vec<u8> {
    let mut header = Vec::new();
    push_element(&mut header, 0x4286, &[1]);
    push_element(&mut header, 0x42F7, &[1]);
    push_element(&mut header, 0x42F2, &[4]);
    push_element(&mut header, 0x42F3, &[8]);
    push_element(&mut header, DOC_TYPE, b"webm");
    push_element(&mut header, 0x4287, &[4]);
    push_element(&mut header, 0x4285, &[2]);
    let mut output = Vec::new();
    push_element(&mut output, EBML, &header);
    output.extend_from_slice(&id_bytes(SEGMENT));
    output.extend_from_slice(&UNKNOWN_SIZE);
    output.extend_from_slice(info);
    push_element(&mut output, TRACKS, entry);
    output
}

fn id_bytes(id: u32) -> Vec<u8> {
    let bytes = id.to_be_bytes();
    let skip = (id.leading_zeros() / 8) as usize;
    bytes[skip.min(3)..].to_vec()
}

fn push_element(output: &mut Vec<u8>, id: u32, body: &[u8]) {
    output.extend_from_slice(&id_bytes(id));
    // Always eight bytes long, which holds any size.
    let size = body.len() as u64 | (1 << 56);
    output.extend_from_slice(&size.to_be_bytes());
    output.extend_from_slice(body);
}

fn take_track(tracks: &mut Vec<Track>, video: bool) -> Option<Track> {
    let candidates = || {
        tracks
            .iter()
            .enumerate()
            .filter(move |(_, track)| track.is_video == video)
    };
    let index = candidates()
        .find(|(_, track)| track.entry_is_default())
        .or_else(|| candidates().next())
        .map(|(index, _)| index)?;
    Some(tracks.remove(index))
}

impl Track {
    fn entry_is_default(&self) -> bool {
        elements(&self.entry)
            .filter_map(Result::ok)
            .find(|element| element.id == TRACK_ENTRY)
            .and_then(|entry| {
                elements(entry.body)
                    .filter_map(Result::ok)
                    .find(|element| element.id == FLAG_DEFAULT)
                    .map(|element| uint(element.body) != 0)
            })
            .unwrap_or(true)
    }
}

fn parse_info(info: &[u8]) -> Result<(u64, Option<f64>)> {
    let mut position = 0;
    read_id(info, &mut position)?;
    read_size(info, &mut position)?;
    let mut tick = 1_000_000;
    let mut duration = None;
    for element in elements(&info[position..]) {
        let element = element?;
        match element.id {
            TIMESTAMP_SCALE => tick = uint(element.body).max(1),
            DURATION => duration = float(element.body),
            _ => {}
        }
    }
    Ok((tick, duration.map(|duration| duration * tick as f64 / 1e9)))
}

/// The tracks this module can stream, the others left out, and whether the file has sound.
fn parse_tracks(tracks: &[u8]) -> Result<(Vec<Track>, bool)> {
    let mut result = Vec::new();
    let mut has_audio = false;
    for element in elements(tracks) {
        let element = element?;
        if element.id != TRACK_ENTRY {
            continue;
        }
        let mut track = Track {
            number: 0,
            is_video: false,
            codec: Codec::Opus,
            codec_id: String::new(),
            codec_private: Vec::new(),
            default_duration: None,
            width: 0,
            height: 0,
            sample_rate: 8000.,
            channels: 1,
            stripped_header: Vec::new(),
            entry: element.bytes.to_vec(),
        };
        let mut kind = 0;
        let mut enabled = true;
        let mut encodable = true;
        for child in elements(element.body) {
            let child = child?;
            match child.id {
                TRACK_NUMBER => track.number = uint(child.body),
                TRACK_TYPE => kind = uint(child.body),
                FLAG_ENABLED => enabled = uint(child.body) != 0,
                CODEC_ID => track.codec_id = string(child.body),
                CODEC_PRIVATE => track.codec_private = child.body.to_vec(),
                DEFAULT_DURATION => track.default_duration = Some(uint(child.body)),
                VIDEO => {
                    for video in elements(child.body) {
                        let video = video?;
                        match video.id {
                            PIXEL_WIDTH => track.width = uint(video.body),
                            PIXEL_HEIGHT => track.height = uint(video.body),
                            _ => {}
                        }
                    }
                }
                AUDIO => {
                    for audio in elements(child.body) {
                        let audio = audio?;
                        match audio.id {
                            SAMPLING_FREQUENCY => {
                                track.sample_rate = float(audio.body).unwrap_or(8000.)
                            }
                            CHANNELS => track.channels = uint(audio.body),
                            _ => {}
                        }
                    }
                }
                CONTENT_ENCODINGS => match stripped_header(child.body)? {
                    Some(header) => track.stripped_header = header,
                    None => encodable = false,
                },
                _ => {}
            }
        }
        has_audio |= kind == 2 && enabled;
        let Some(codec) = Codec::for_id(&track.codec_id) else {
            if kind == 1 {
                // A video track that can't be streamed makes the whole file play the old way.
                track.is_video = true;
                track.number = 0;
                result.push(track);
            }
            continue;
        };
        track.codec = codec;
        track.is_video = kind == 1;
        let usable = enabled
            && encodable
            && (kind == 1 || kind == 2)
            && (track.stripped_header.is_empty() || !codec.is_webm())
            && (!matches!(codec, Codec::Avc | Codec::Hevc | Codec::Av1)
                || !track.codec_private.is_empty());
        if usable {
            result.push(track);
        } else if kind == 1 {
            track.number = 0;
            result.push(track);
        }
    }
    // Tracks that can't be streamed stand in only to keep their kind from being chosen.
    if result
        .iter()
        .any(|track| track.is_video && track.number == 0)
        && !result
            .iter()
            .any(|track| track.is_video && track.number != 0)
    {
        bail!("the file's video can't be streamed");
    }
    result.retain(|track| track.number != 0);
    Ok((result, has_audio))
}

/// The header stripped off each frame, empty for no encoding, or `None` for an encoding that
/// can't be undone here.
fn stripped_header(encodings: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut header = Vec::new();
    for encoding in elements(encodings) {
        let encoding = encoding?;
        if encoding.id != CONTENT_ENCODING {
            continue;
        }
        let mut compression = None;
        for child in elements(encoding.body) {
            let child = child?;
            if child.id == CONTENT_COMPRESSION {
                compression = Some(child.body);
            } else if child.id == 0x5035 {
                return Ok(None);
            }
        }
        let Some(compression) = compression else {
            return Ok(None);
        };
        let mut algorithm = 0;
        let mut settings = Vec::new();
        for child in elements(compression) {
            let child = child?;
            match child.id {
                CONTENT_COMP_ALGO => algorithm = uint(child.body),
                CONTENT_COMP_SETTINGS => settings = child.body.to_vec(),
                _ => {}
            }
        }
        if algorithm != HEADER_STRIPPING {
            return Ok(None);
        }
        header.extend_from_slice(&settings);
    }
    Ok(Some(header))
}

fn seek_position(seek_head: &[u8], target: u32) -> Result<Option<u64>> {
    for seek in elements(seek_head) {
        let seek = seek?;
        if seek.id != SEEK {
            continue;
        }
        let mut id = None;
        let mut position = None;
        for child in elements(seek.body) {
            let child = child?;
            match child.id {
                SEEK_ID => id = Some(uint(child.body) as u32),
                SEEK_POSITION => position = Some(uint(child.body)),
                _ => {}
            }
        }
        if id == Some(target) {
            return Ok(position);
        }
    }
    Ok(None)
}

fn parse_cues(cues: &[u8], track: u64, data_start: u64) -> Result<Vec<SegmentStart>> {
    let mut starts = Vec::new();
    for point in elements(cues) {
        let point = point?;
        if point.id != CUE_POINT {
            continue;
        }
        let mut time = None;
        let mut cluster = None;
        for child in elements(point.body) {
            let child = child?;
            match child.id {
                CUE_TIME => time = Some(uint(child.body) as i64),
                CUE_TRACK_POSITIONS => {
                    let mut cue_track = None;
                    let mut position = None;
                    for position_child in elements(child.body) {
                        let position_child = position_child?;
                        match position_child.id {
                            CUE_TRACK => cue_track = Some(uint(position_child.body)),
                            CUE_CLUSTER_POSITION => position = Some(uint(position_child.body)),
                            _ => {}
                        }
                    }
                    if cue_track == Some(track) {
                        cluster = position;
                    }
                }
                _ => {}
            }
        }
        if let (Some(time), Some(cluster)) = (time, cluster) {
            starts.push(SegmentStart {
                time,
                cluster: data_start + cluster,
            });
        }
    }
    starts.sort_by_key(|start| start.time);
    starts.dedup_by_key(|start| start.time);
    Ok(starts)
}

fn mime_type(track: &Track) -> String {
    let codecs = match track.codec {
        Codec::Vp8 => "vp8".to_string(),
        Codec::Vp9 => "vp9".to_string(),
        Codec::Opus => "opus".to_string(),
        Codec::Vorbis => "vorbis".to_string(),
        Codec::Av1 => av1_codec_string(&track.codec_private),
        Codec::Avc => match track.codec_private.get(1..4) {
            Some(bytes) => format!("avc1.{:02X}{:02X}{:02X}", bytes[0], bytes[1], bytes[2]),
            None => "avc1.42E01E".to_string(),
        },
        Codec::Hevc => hevc_codec_string(&track.codec_private),
        Codec::Aac => format!("mp4a.40.{}", aac_object_type(track)),
        Codec::Ac3 => "ac-3".to_string(),
        Codec::Eac3 => "ec-3".to_string(),
        Codec::Mp3 => return "audio/mpeg".to_string(),
    };
    let container = if track.codec.is_webm() { "webm" } else { "mp4" };
    let kind = if track.is_video { "video" } else { "audio" };
    format!("{kind}/{container}; codecs=\"{codecs}\"")
}

fn av1_codec_string(config: &[u8]) -> String {
    let (Some(&first), Some(&second)) = (config.get(1), config.get(2)) else {
        return "av01.0.08M.08".to_string();
    };
    let profile = first >> 5;
    let level = first & 0x1F;
    let tier = if second & 0x80 != 0 { 'H' } else { 'M' };
    let depth = if second & 0x40 == 0 {
        8
    } else if second & 0x20 != 0 {
        12
    } else {
        10
    };
    format!("av01.{profile}.{level:02}{tier}.{depth:02}")
}

fn hevc_codec_string(config: &[u8]) -> String {
    let Some(config) = config.get(..13) else {
        return "hvc1.1.6.L93.B0".to_string();
    };
    let space = ["", "A", "B", "C"][usize::from(config[1] >> 6)];
    let tier = if config[1] & 0x20 != 0 { 'H' } else { 'L' };
    let profile = config[1] & 0x1F;
    let compatibility =
        u32::from_be_bytes([config[2], config[3], config[4], config[5]]).reverse_bits();
    let mut constraints = config[6..12].to_vec();
    while constraints.last() == Some(&0) {
        constraints.pop();
    }
    let mut text = format!(
        "hvc1.{space}{profile}.{compatibility:X}.{tier}{}",
        config[12]
    );
    for byte in constraints {
        text.push_str(&format!(".{byte:X}"));
    }
    text
}

fn aac_object_type(track: &Track) -> u8 {
    match track.codec_private.first() {
        Some(byte) => (byte >> 3).max(1),
        None if track.codec_id.contains("MAIN") => 1,
        None if track.codec_id.contains("SSR") => 3,
        None if track.codec_id.contains("LTP") => 4,
        None => 2,
    }
}

/// The AudioSpecificConfig of an AAC track, made up when the file has none.
fn aac_config(track: &Track) -> Vec<u8> {
    if !track.codec_private.is_empty() {
        return track.codec_private.clone();
    }
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let rate = track.sample_rate as u32;
    let index = RATES.iter().position(|&known| known == rate).unwrap_or(4) as u16;
    let channels = (track.channels.min(7)) as u16;
    let config = (u16::from(aac_object_type(track)) << 11) | (index << 7) | (channels << 3);
    config.to_be_bytes().to_vec()
}

struct Fragment<'a> {
    sequence: u32,
    base_decode_time: u64,
    samples: Vec<FragmentSample<'a>>,
}

struct FragmentSample<'a> {
    duration: u32,
    composition_offset: i32,
    keyframe: bool,
    data: &'a [u8],
}

impl Fragment<'_> {
    fn to_bytes(&self) -> Vec<u8> {
        const SYNC: u32 = 0x0200_0000;
        const NOT_SYNC: u32 = 0x0101_0000;
        let mut trun = Vec::new();
        trun.extend_from_slice(&(self.samples.len() as u32).to_be_bytes());
        let data_offset_position = trun.len();
        trun.extend_from_slice(&0u32.to_be_bytes());
        for sample in &self.samples {
            trun.extend_from_slice(&sample.duration.to_be_bytes());
            trun.extend_from_slice(&(sample.data.len() as u32).to_be_bytes());
            let flags = if sample.keyframe { SYNC } else { NOT_SYNC };
            trun.extend_from_slice(&flags.to_be_bytes());
            trun.extend_from_slice(&sample.composition_offset.to_be_bytes());
        }
        // Version 1, with signed composition offsets; data offset, duration, size, flags and
        // composition offset for each sample.
        let trun = full_box(b"trun", 1, 0x000F01, &trun);
        let mut tfdt = Vec::new();
        tfdt.extend_from_slice(&self.base_decode_time.to_be_bytes());
        let tfdt = full_box(b"tfdt", 1, 0, &tfdt);
        // The samples' offsets count from the start of the moof.
        let tfhd = full_box(b"tfhd", 0, 0x02_0000, &1u32.to_be_bytes());
        let traf = mp4_box(b"traf", &[tfhd, tfdt, trun].concat());
        let mfhd = full_box(b"mfhd", 0, 0, &self.sequence.to_be_bytes());
        let mut moof = mp4_box(b"moof", &[mfhd, traf].concat());
        // moof, traf's header, tfhd, tfdt, then trun's header, version and flags, and count.
        let trun_position = moof.len() - (8 + 4 + 4 + self.samples.len() * 16 + 4);
        let data_offset = (moof.len() + 8) as u32;
        let position = trun_position + 12 + data_offset_position;
        moof[position..position + 4].copy_from_slice(&data_offset.to_be_bytes());
        let data = self
            .samples
            .iter()
            .flat_map(|sample| sample.data.iter().copied())
            .collect::<Vec<_>>();
        moof.extend_from_slice(&mp4_box(b"mdat", &data));
        moof
    }
}

fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(body.len() + 8);
    output.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    output.extend_from_slice(kind);
    output.extend_from_slice(body);
    output
}

fn full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(body.len() + 4);
    content.push(version);
    content.extend_from_slice(&flags.to_be_bytes()[1..]);
    content.extend_from_slice(body);
    mp4_box(kind, &content)
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn mp4_init(track: &Track, timescale: u32, first_frame: Option<&[u8]>) -> Result<Vec<u8>> {
    let ftyp = mp4_box(
        b"ftyp",
        &[
            &b"isom"[..],
            &0x200u32.to_be_bytes(),
            b"isom",
            b"iso6",
            b"mp41",
        ]
        .concat(),
    );

    let mut mvhd = vec![0; 8];
    mvhd.extend_from_slice(&timescale.to_be_bytes());
    mvhd.extend_from_slice(&[0; 4]);
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd.extend_from_slice(&[0; 10]);
    MATRIX
        .iter()
        .for_each(|value| mvhd.extend_from_slice(&value.to_be_bytes()));
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&2u32.to_be_bytes());
    let mvhd = full_box(b"mvhd", 0, 0, &mvhd);

    let mut tkhd = vec![0; 8];
    tkhd.extend_from_slice(&1u32.to_be_bytes());
    tkhd.extend_from_slice(&[0; 4]);
    tkhd.extend_from_slice(&[0; 4]);
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&[0; 4]);
    let volume: u16 = if track.is_video { 0 } else { 0x0100 };
    tkhd.extend_from_slice(&volume.to_be_bytes());
    tkhd.extend_from_slice(&[0; 2]);
    MATRIX
        .iter()
        .for_each(|value| tkhd.extend_from_slice(&value.to_be_bytes()));
    tkhd.extend_from_slice(&((track.width.min(0xFFFF) as u32) << 16).to_be_bytes());
    tkhd.extend_from_slice(&((track.height.min(0xFFFF) as u32) << 16).to_be_bytes());
    let tkhd = full_box(b"tkhd", 0, 3, &tkhd);

    let mut mdhd = vec![0; 8];
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&[0; 4]);
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd.extend_from_slice(&[0; 2]);
    let mdhd = full_box(b"mdhd", 0, 0, &mdhd);

    let (handler, name): (&[u8; 4], &[u8]) = if track.is_video {
        (b"vide", b"Video\0")
    } else {
        (b"soun", b"Audio\0")
    };
    let hdlr = full_box(
        b"hdlr",
        0,
        0,
        &[&[0; 4][..], handler, &[0; 12], name].concat(),
    );
    let media_header = if track.is_video {
        full_box(b"vmhd", 0, 1, &[0; 8])
    } else {
        full_box(b"smhd", 0, 0, &[0; 4])
    };
    let dref = full_box(
        b"dref",
        0,
        0,
        &[&1u32.to_be_bytes()[..], &full_box(b"url ", 0, 1, &[])].concat(),
    );
    let dinf = mp4_box(b"dinf", &dref);
    let stsd = full_box(
        b"stsd",
        0,
        0,
        &[&1u32.to_be_bytes()[..], &sample_entry(track, first_frame)?].concat(),
    );
    let empty = 0u32.to_be_bytes();
    let stbl = mp4_box(
        b"stbl",
        &[
            stsd,
            full_box(b"stts", 0, 0, &empty),
            full_box(b"stsc", 0, 0, &empty),
            full_box(b"stsz", 0, 0, &[0; 8]),
            full_box(b"stco", 0, 0, &empty),
        ]
        .concat(),
    );
    let minf = mp4_box(b"minf", &[media_header, dinf, stbl].concat());
    let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
    let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
    let mut trex = Vec::new();
    for value in [1u32, 1, 0, 0, 0] {
        trex.extend_from_slice(&value.to_be_bytes());
    }
    let mvex = mp4_box(b"mvex", &full_box(b"trex", 0, 0, &trex));
    let moov = mp4_box(b"moov", &[mvhd, trak, mvex].concat());
    Ok([ftyp, moov].concat())
}

fn sample_entry(track: &Track, first_frame: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut entry = vec![0; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    if track.is_video {
        let (kind, config_kind): (&[u8; 4], &[u8; 4]) = match track.codec {
            Codec::Avc => (b"avc1", b"avcC"),
            Codec::Hevc => (b"hvc1", b"hvcC"),
            codec => bail!("{codec:?} isn't carried in MP4 here"),
        };
        entry.extend_from_slice(&[0; 16]);
        entry.extend_from_slice(&(track.width.min(0xFFFF) as u16).to_be_bytes());
        entry.extend_from_slice(&(track.height.min(0xFFFF) as u16).to_be_bytes());
        entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        entry.extend_from_slice(&[0; 4]);
        entry.extend_from_slice(&1u16.to_be_bytes());
        entry.extend_from_slice(&[0; 32]);
        entry.extend_from_slice(&0x0018u16.to_be_bytes());
        entry.extend_from_slice(&0xFFFFu16.to_be_bytes());
        entry.extend_from_slice(&mp4_box(config_kind, &track.codec_private));
        return Ok(mp4_box(kind, &entry));
    }
    entry.extend_from_slice(&[0; 8]);
    entry.extend_from_slice(&(track.channels.clamp(1, 0xFFFF) as u16).to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&[0; 4]);
    let rate = (track.sample_rate as u32).min(0xFFFF);
    entry.extend_from_slice(&(rate << 16).to_be_bytes());
    let kind: &[u8; 4] = match track.codec {
        Codec::Aac => {
            entry.extend_from_slice(&esds(&aac_config(track)));
            b"mp4a"
        }
        Codec::Ac3 => {
            let frame = first_frame.context("the file has no AC-3 frame")?;
            entry.extend_from_slice(&mp4_box(b"dac3", &ac3_config(frame)?));
            b"ac-3"
        }
        Codec::Eac3 => {
            let frame = first_frame.context("the file has no E-AC-3 frame")?;
            entry.extend_from_slice(&mp4_box(b"dec3", &eac3_config(frame)?));
            b"ec-3"
        }
        codec => bail!("{codec:?} isn't carried in MP4 here"),
    };
    Ok(mp4_box(kind, &entry))
}

/// The descriptor of an AAC track, around its AudioSpecificConfig.
fn esds(specific: &[u8]) -> Vec<u8> {
    fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
        let length = body.len() as u32;
        let mut output = vec![
            tag,
            0x80 | ((length >> 21) & 0x7F) as u8,
            0x80 | ((length >> 14) & 0x7F) as u8,
            0x80 | ((length >> 7) & 0x7F) as u8,
            (length & 0x7F) as u8,
        ];
        output.extend_from_slice(body);
        output
    }
    // MPEG-4 audio, an audio stream.
    let mut config = vec![0x40, 0x15, 0, 0, 0];
    config.extend_from_slice(&[0; 8]);
    config.extend_from_slice(&descriptor(5, specific));
    let mut stream = vec![0, 1, 0];
    stream.extend_from_slice(&descriptor(4, &config));
    stream.extend_from_slice(&descriptor(6, &[2]));
    full_box(b"esds", 0, 0, &descriptor(3, &stream))
}

struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl Bits<'_> {
    fn read(&mut self, count: usize) -> Result<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = *self
                .data
                .get(self.position / 8)
                .context("a cut-off frame header")?;
            let bit = (byte >> (7 - self.position % 8)) & 1;
            value = (value << 1) | u32::from(bit);
            self.position += 1;
        }
        Ok(value)
    }
}

fn ac3_config(frame: &[u8]) -> Result<Vec<u8>> {
    ensure!(frame.starts_with(&[0x0B, 0x77]), "not an AC-3 frame");
    let mut bits = Bits {
        data: frame,
        position: 32,
    };
    let sample_rate_code = bits.read(2)?;
    let frame_size_code = bits.read(6)?;
    let stream_id = bits.read(5)?;
    let service = bits.read(3)?;
    let mode = bits.read(3)?;
    if mode & 1 != 0 && mode != 1 {
        bits.read(2)?;
    }
    if mode & 4 != 0 {
        bits.read(2)?;
    }
    if mode == 2 {
        bits.read(2)?;
    }
    let lfe = bits.read(1)?;
    let config = (sample_rate_code << 22)
        | (stream_id << 17)
        | (service << 14)
        | (mode << 11)
        | (lfe << 10)
        | ((frame_size_code >> 1) << 5);
    Ok(config.to_be_bytes()[1..].to_vec())
}

fn eac3_config(frame: &[u8]) -> Result<Vec<u8>> {
    ensure!(frame.starts_with(&[0x0B, 0x77]), "not an E-AC-3 frame");
    let mut bits = Bits {
        data: frame,
        position: 16,
    };
    bits.read(2)?;
    bits.read(3)?;
    let frame_size = (bits.read(11)? + 1) * 2;
    let sample_rate_code = bits.read(2)?;
    let (rate, blocks) = if sample_rate_code == 3 {
        let reduced = bits.read(2)?;
        ([24000, 22050, 16000, 0][reduced as usize], 6)
    } else {
        let blocks = [1, 2, 3, 6][bits.read(2)? as usize];
        ([48000, 44100, 32000, 0][sample_rate_code as usize], blocks)
    };
    let mode = bits.read(3)?;
    let lfe = bits.read(1)?;
    let stream_id = bits.read(5)?;
    let data_rate = if rate == 0 {
        0
    } else {
        frame_size * 8 * rate / (256 * blocks) / 1000
    };
    let mut config = Vec::new();
    config.extend_from_slice(&((data_rate.min(0x1FFF) as u16) << 3).to_be_bytes());
    let fields = (sample_rate_code.min(2) << 22) | (stream_id << 17) | (mode << 9) | (lfe << 8);
    config.extend_from_slice(&fields.to_be_bytes()[1..]);
    Ok(config)
}

struct Element<'a> {
    id: u32,
    body: &'a [u8],
    /// The whole element, header included.
    bytes: &'a [u8],
}

fn elements(data: &[u8]) -> impl Iterator<Item = Result<Element<'_>>> {
    let mut position = 0;
    let mut failed = false;
    std::iter::from_fn(move || {
        if failed || position >= data.len() {
            return None;
        }
        let start = position;
        let element = (|| {
            let id = read_id(data, &mut position)?;
            let size = read_size(data, &mut position)?.context("an element with no size")?;
            let end = position
                .checked_add(usize::try_from(size)?)
                .filter(|&end| end <= data.len())
                .context("an element past its parent's end")?;
            let body = &data[position..end];
            position = end;
            Ok(Element {
                id,
                body,
                bytes: &data[start..end],
            })
        })();
        failed = element.is_err();
        Some(element)
    })
}

/// An element ID, marker bits kept.
fn read_id(data: &[u8], position: &mut usize) -> Result<u32> {
    let first = *data.get(*position).context("an element past the end")?;
    let length = first.leading_zeros() as usize + 1;
    ensure!(length <= 4, "an element ID longer than four bytes");
    let bytes = data
        .get(*position..*position + length)
        .context("a cut-off element ID")?;
    *position += length;
    Ok(bytes
        .iter()
        .fold(0, |id, &byte| (id << 8) | u32::from(byte)))
}

/// A variable-length size, or `None` for an unknown one.
fn read_size(data: &[u8], position: &mut usize) -> Result<Option<u64>> {
    let first = *data.get(*position).context("a size past the end")?;
    let length = first.leading_zeros() as usize + 1;
    ensure!(length <= 8, "an invalid element size");
    let bytes = data
        .get(*position..*position + length)
        .context("a cut-off element size")?;
    *position += length;
    let mask = if length == 8 { 0 } else { 0xFF >> length };
    let value = bytes[1..]
        .iter()
        .fold(u64::from(first & mask), |value, &byte| {
            (value << 8) | u64::from(byte)
        });
    let all_ones = (1u64 << (7 * length)) - 1;
    Ok((value != all_ones).then_some(value))
}

fn uint(body: &[u8]) -> u64 {
    body.iter()
        .take(8)
        .fold(0, |value, &byte| (value << 8) | u64::from(byte))
}

fn float(body: &[u8]) -> Option<f64> {
    match body.len() {
        4 => Some(f64::from(f32::from_be_bytes(body.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(body.try_into().ok()?)),
        _ => None,
    }
}

fn string(body: &[u8]) -> String {
    String::from_utf8_lossy(body)
        .trim_end_matches('\0')
        .to_string()
}

fn read_header(file: &mut File, offset: u64) -> Result<(u32, Option<u64>, u64)> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = [0; 12];
    let mut filled = 0;
    while filled < buffer.len() {
        let read = file.read(&mut buffer[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    let data = &buffer[..filled];
    let mut position = 0;
    let id = read_id(data, &mut position)?;
    let size = read_size(data, &mut position)?;
    Ok((id, size, position as u64))
}

fn read_at(file: &mut File, offset: u64, length: u64) -> Result<Vec<u8>> {
    ensure!(length <= MAX_SEGMENT_BYTES, "an element too large to read");
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0; usize::try_from(length)?];
    file.read_exact(&mut buffer)
        .map_err(|error| anyhow!("reading {length} bytes at {offset}: {error}"))?;
    Ok(buffer)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn element(id: u32, body: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        push_element(&mut output, id, body);
        output
    }

    fn uint_element(id: u32, value: u64) -> Vec<u8> {
        element(id, &value.to_be_bytes())
    }

    fn simple_block(track: u8, relative: i16, keyframe: bool, data: &[u8]) -> Vec<u8> {
        let mut body = vec![0x80 | track];
        body.extend_from_slice(&relative.to_be_bytes());
        body.push(if keyframe { 0x80 } else { 0 });
        body.extend_from_slice(data);
        element(SIMPLE_BLOCK, &body)
    }

    fn track_entry(number: u64, kind: u64, codec: &str, private: &[u8]) -> Vec<u8> {
        let mut body = [
            uint_element(TRACK_NUMBER, number),
            uint_element(TRACK_TYPE, kind),
            element(CODEC_ID, codec.as_bytes()),
        ]
        .concat();
        if !private.is_empty() {
            body.extend_from_slice(&element(CODEC_PRIVATE, private));
        }
        if kind == 1 {
            body.extend_from_slice(&element(
                VIDEO,
                &[
                    uint_element(PIXEL_WIDTH, 640),
                    uint_element(PIXEL_HEIGHT, 360),
                ]
                .concat(),
            ));
        } else {
            body.extend_from_slice(&element(
                AUDIO,
                &[
                    element(SAMPLING_FREQUENCY, &48000f64.to_be_bytes()),
                    uint_element(CHANNELS, 2),
                ]
                .concat(),
            ));
        }
        element(TRACK_ENTRY, &body)
    }

    /// A file of two-second clusters, each starting with a video keyframe, with cues at the
    /// end, the way ffmpeg writes them.
    pub(crate) fn write_file(
        video_codec: &str,
        video_private: &[u8],
        audio_codec: &str,
    ) -> tempfile::NamedTempFile {
        let header = element(EBML, &[element(DOC_TYPE, b"matroska")].concat());
        let info = element(
            INFO,
            &[
                uint_element(TIMESTAMP_SCALE, 1_000_000),
                element(DURATION, &6000f64.to_be_bytes()),
            ]
            .concat(),
        );
        let tracks = element(
            TRACKS,
            &[
                track_entry(1, 1, video_codec, video_private),
                track_entry(2, 2, audio_codec, &[0x11, 0x90]),
            ]
            .concat(),
        );
        let mut clusters = Vec::new();
        for cluster in 0..3i16 {
            let mut body = uint_element(TIMESTAMP, cluster as u64 * 2000);
            for frame in 0..4i16 {
                body.extend_from_slice(&simple_block(
                    1,
                    frame * 500,
                    frame == 0,
                    &[cluster as u8, frame as u8],
                ));
                body.extend_from_slice(&simple_block(2, frame * 500, true, &[0xAA, frame as u8]));
            }
            clusters.push(element(CLUSTER, &body));
        }
        let seek_head_size = element(
            SEEK_HEAD,
            &element(
                SEEK,
                &[
                    uint_element(SEEK_ID, CUES as u64),
                    uint_element(SEEK_POSITION, 0),
                ]
                .concat(),
            ),
        )
        .len();
        let mut data_offset = seek_head_size + info.len() + tracks.len();
        let mut cue_points = Vec::new();
        for (index, cluster) in clusters.iter().enumerate() {
            cue_points.extend_from_slice(&element(
                CUE_POINT,
                &[
                    uint_element(CUE_TIME, index as u64 * 2000),
                    element(
                        CUE_TRACK_POSITIONS,
                        &[
                            uint_element(CUE_TRACK, 1),
                            uint_element(CUE_CLUSTER_POSITION, data_offset as u64),
                        ]
                        .concat(),
                    ),
                ]
                .concat(),
            ));
            data_offset += cluster.len();
        }
        let seek_head = element(
            SEEK_HEAD,
            &element(
                SEEK,
                &[
                    uint_element(SEEK_ID, CUES as u64),
                    uint_element(SEEK_POSITION, data_offset as u64),
                ]
                .concat(),
            ),
        );
        let segment_body = [
            seek_head,
            info,
            tracks,
            clusters.concat(),
            element(CUES, &cue_points),
        ]
        .concat();
        let file = tempfile::Builder::new().suffix(".mkv").tempfile().unwrap();
        std::fs::write(
            file.path(),
            [header, element(SEGMENT, &segment_body)].concat(),
        )
        .unwrap();
        file
    }

    #[test]
    fn test_webm_tracks_are_passed_on_by_keyframe() {
        let file = write_file("V_VP9", &[], "A_OPUS");
        let matroska = Matroska::open(file.path()).unwrap();
        let index: serde_json::Value =
            serde_json::from_slice(&matroska.respond("index").unwrap().0).unwrap();
        assert_eq!(index["duration"], 6.0);
        assert_eq!(index["segments"], serde_json::json!([0.0, 2.0, 4.0]));
        assert_eq!(index["tracks"][0]["type"], "video/webm; codecs=\"vp9\"");
        assert_eq!(index["tracks"][1]["type"], "audio/webm; codecs=\"opus\"");

        let init = matroska.respond("init/1").unwrap().0;
        let mut position = 0;
        assert_eq!(read_id(&init, &mut position).unwrap(), EBML);
        assert!(init.windows(4).any(|window| window == b"webm"));
        assert!(init.windows(5).any(|window| window == b"V_VP9"));
        assert!(!init.windows(6).any(|window| window == b"A_OPUS"));

        let segment = matroska.respond("segment/1/1").unwrap().0;
        let clusters = elements(&segment).collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(clusters.len(), 1);
        let mut blocks = Vec::new();
        parse_cluster(clusters[0].body.to_vec(), &mut blocks).unwrap();
        let frames = blocks
            .iter()
            .map(|block| {
                (
                    block.track,
                    block.time,
                    block.cluster[block.body.end - 2..block.body.end].to_vec(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            frames,
            (0..4)
                .map(|frame| (1, 2000 + frame * 500, vec![1, frame as u8]))
                .collect::<Vec<_>>()
        );
        assert!(matroska.respond("segment/2/2").unwrap().0.len() > 0);
        assert!(matroska.respond("segment/3/0").is_err());
    }

    #[test]
    fn test_other_tracks_are_rewrapped_as_mp4() {
        let avc_config = [1, 0x64, 0, 0x1F, 0xFF, 0xE0, 0];
        let file = write_file("V_MPEG4/ISO/AVC", &avc_config, "A_AAC");
        let matroska = Matroska::open(file.path()).unwrap();
        let index: serde_json::Value =
            serde_json::from_slice(&matroska.respond("index").unwrap().0).unwrap();
        assert_eq!(
            index["tracks"][0]["type"],
            "video/mp4; codecs=\"avc1.64001F\""
        );
        assert_eq!(
            index["tracks"][1]["type"],
            "audio/mp4; codecs=\"mp4a.40.2\""
        );

        let init = matroska.respond("init/1").unwrap().0;
        assert_eq!(&init[4..8], b"ftyp");
        assert!(init.windows(4).any(|window| window == b"avcC"));
        let audio_init = matroska.respond("init/2").unwrap().0;
        assert!(audio_init.windows(4).any(|window| window == b"esds"));

        let fragment = matroska.respond("segment/1/2").unwrap().0;
        let moof_size = u32::from_be_bytes(fragment[0..4].try_into().unwrap()) as usize;
        assert_eq!(&fragment[4..8], b"moof");
        assert_eq!(&fragment[moof_size + 4..moof_size + 8], b"mdat");
        assert_eq!(
            &fragment[moof_size + 8..],
            &[2, 0, 2, 1, 2, 2, 2, 3],
            "the last segment's frames, in order"
        );
        let trun = fragment
            .windows(4)
            .position(|window| window == b"trun")
            .unwrap();
        let count = u32::from_be_bytes(fragment[trun + 8..trun + 12].try_into().unwrap());
        let data_offset = u32::from_be_bytes(fragment[trun + 12..trun + 16].try_into().unwrap());
        assert_eq!(count, 4);
        assert_eq!(data_offset as usize, moof_size + 8);
        let tfdt = fragment
            .windows(4)
            .position(|window| window == b"tfdt")
            .unwrap();
        let base = u64::from_be_bytes(fragment[tfdt + 8..tfdt + 16].try_into().unwrap());
        assert_eq!(base, 4000);
        let first_duration = u32::from_be_bytes(fragment[trun + 16..trun + 20].try_into().unwrap());
        assert_eq!(first_duration, 500);
    }

    #[test]
    fn test_sound_webkit_cant_stream() {
        let file = write_file("V_VP9", &[], "A_FLAC");
        let matroska = Matroska::open(file.path()).unwrap();
        let index: serde_json::Value =
            serde_json::from_slice(&matroska.respond("index").unwrap().0).unwrap();
        assert_eq!(index["silent"], true);
        assert_eq!(index["tracks"].as_array().unwrap().len(), 1);

        let file = write_file("V_VP9", &[], "A_MPEG/L3");
        let matroska = Matroska::open(file.path()).unwrap();
        let index: serde_json::Value =
            serde_json::from_slice(&matroska.respond("index").unwrap().0).unwrap();
        assert_eq!(index["silent"], false);
        assert_eq!(index["tracks"][1]["type"], "audio/mpeg");
        assert_eq!(index["tracks"][1]["raw"], true);
        assert!(matroska.respond("init/2").unwrap().0.is_empty());
        let segment = matroska.respond("segment/2/1").unwrap().0;
        assert_eq!(f64::from_be_bytes(segment[..8].try_into().unwrap()), 2.0);
        assert_eq!(&segment[8..], &[0xAA, 0, 0xAA, 1, 0xAA, 2, 0xAA, 3]);
    }

    #[test]
    fn test_files_that_cant_be_streamed() {
        let file = write_file("V_THEORA", &[], "A_OPUS");
        assert!(Matroska::open(file.path()).is_err());
        let file = tempfile::Builder::new().suffix(".mkv").tempfile().unwrap();
        std::fs::write(file.path(), b"not a video").unwrap();
        assert!(Matroska::open(file.path()).is_err());
    }

    #[test]
    fn test_laced_frames_are_split() {
        let track = Track {
            number: 2,
            is_video: false,
            codec: Codec::Aac,
            codec_id: "A_AAC".into(),
            codec_private: Vec::new(),
            default_duration: None,
            width: 0,
            height: 0,
            sample_rate: 48000.,
            channels: 2,
            stripped_header: vec![0xFF],
            entry: Vec::new(),
        };
        // Xiph lacing: three frames of 2, 300 and 1 bytes.
        let mut body = vec![0x82, 0, 0, 0x02, 2, 2, 255, 45];
        body.extend_from_slice(&[1, 1]);
        body.extend(std::iter::repeat_n(2, 300));
        body.push(3);
        let cluster = element(SIMPLE_BLOCK, &body);
        let mut blocks = Vec::new();
        parse_cluster(cluster, &mut blocks).unwrap();
        let frames = blocks[0].frames(&track).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0], [0xFF, 1, 1]);
        assert_eq!(frames[1].len(), 301);
        assert_eq!(frames[2], [0xFF, 3]);
    }
}
