//! A fragmented MP4 writer for one H.264 track. It stores the samples the screen helper encodes
//! as they are, without re-encoding. The file starts with `ftyp` and `moov`, and then has one
//! `moof` and `mdat` for each sample, so it stays a valid MP4 up to its last fragment.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The media timescale: ticks per second.
const TIMESCALE: u32 = 90_000;
/// The duration of the last sample when there is no previous duration: 1/30 s.
const DEFAULT_DURATION: u32 = TIMESCALE / 30;
/// The time a sample gets after the previous one when its own time is not later.
const MIN_STEP_US: i64 = 1_000;
const TRACK_ID: u32 = 1;

/// A sample waits here until the next one gives its duration.
struct Held {
    data: Vec<u8>,
    key: bool,
    /// Media time in ticks.
    time: u64,
}

pub(super) struct Mp4Writer {
    file: File,
    bytes: u64,
    /// The capture time of the first sample, in Unix microseconds.
    first_us: Option<i64>,
    /// The capture time of the last sample, after any fix.
    last_us: i64,
    held: Option<Held>,
    last_duration: Option<u32>,
    sequence: u32,
}

impl Mp4Writer {
    /// Creates `path` (mode 0600, fails if it exists) and writes ftyp + moov for one H.264 track.
    /// `avcc` is the AVCDecoderConfigurationRecord, `width`/`height` the coded size.
    pub(super) fn create(path: &Path, avcc: &[u8], width: u32, height: u32) -> std::io::Result<Self> {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        let mut head = ftyp();
        head.extend(moov(avcc, width, height));
        file.write_all(&head)?;
        Ok(Self {
            file,
            bytes: head.len() as u64,
            first_us: None,
            last_us: 0,
            held: None,
            last_duration: None,
            sequence: 0,
        })
    }

    /// Appends one sample in AVCC form. Samples come in capture order. A sample with a time not
    /// after the previous one gets the previous time + 1 ms. Samples before the first keyframe
    /// are dropped.
    pub(super) fn push(&mut self, sample: &[u8], key: bool, captured_us: i64) -> std::io::Result<()> {
        let first = match self.first_us {
            Some(first) => first,
            None if !key => return Ok(()),
            None => {
                self.first_us = Some(captured_us);
                self.last_us = captured_us;
                captured_us
            }
        };
        if self.held.is_some() {
            self.last_us = if captured_us > self.last_us { captured_us } else { self.last_us + MIN_STEP_US };
        }
        let time = ticks(self.last_us - first);
        if let Some(held) = self.held.take() {
            let duration = u32::try_from(time - held.time).unwrap_or(u32::MAX);
            self.write_fragment(&held, duration)?;
        }
        self.held = Some(Held { data: sample.to_vec(), key, time });
        Ok(())
    }

    /// Writes the held sample and returns the bytes written in total.
    pub(super) fn finish(mut self) -> std::io::Result<u64> {
        if let Some(held) = self.held.take() {
            let duration = self.last_duration.unwrap_or(DEFAULT_DURATION);
            self.write_fragment(&held, duration)?;
        }
        self.file.flush()?;
        Ok(self.bytes)
    }

    pub(super) fn bytes(&self) -> u64 {
        self.bytes
    }

    fn write_fragment(&mut self, sample: &Held, duration: u32) -> std::io::Result<()> {
        self.sequence += 1;
        let size = u32::try_from(sample.data.len() + 8)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "sample too large"))?;
        let mut out = moof(self.sequence, sample, duration);
        out.extend(size.to_be_bytes());
        out.extend(b"mdat");
        out.extend(&sample.data);
        self.file.write_all(&out)?;
        self.bytes += out.len() as u64;
        self.last_duration = Some(duration);
        Ok(())
    }
}

/// Microseconds to ticks of `TIMESCALE`.
fn ticks(us: i64) -> u64 {
    (us.max(0) as u64) * u64::from(TIMESCALE) / 1_000_000
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend(((body.len() + 8) as u32).to_be_bytes());
    out.extend(kind);
    out.extend(body);
    out
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(body.len() + 4);
    inner.extend((u32::from(version) << 24 | flags).to_be_bytes());
    inner.extend(body);
    boxed(kind, &inner)
}

fn u32s(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn ftyp() -> Vec<u8> {
    boxed(b"ftyp", b"isom\0\0\x02\0isomiso5avc1")
}

fn moov(avcc: &[u8], width: u32, height: u32) -> Vec<u8> {
    // mvhd: times, timescale 1000, duration 0, rate, volume, reserved, matrix, pre_defined, next track.
    let mut mvhd = u32s(&[0, 0, 1000, 0, 0x0001_0000]);
    mvhd.extend([0x01, 0x00]);
    mvhd.extend([0; 10]);
    mvhd.extend(u32s(&MATRIX));
    mvhd.extend([0; 24]);
    mvhd.extend(u32s(&[TRACK_ID + 1]));

    // tkhd, enabled and in movie: times, track, reserved, duration, reserved, layer etc, matrix, size.
    let mut tkhd = u32s(&[0, 0, TRACK_ID, 0, 0, 0, 0, 0, 0]);
    tkhd.extend(u32s(&MATRIX));
    tkhd.extend(u32s(&[width << 16, height << 16]));

    let mut mdhd = u32s(&[0, 0, TIMESCALE, 0]);
    mdhd.extend([0x55, 0xc4, 0, 0]); // "und"
    let mut hdlr = u32s(&[0]);
    hdlr.extend(b"vide");
    hdlr.extend([0; 12]);
    hdlr.extend(b"VideoHandler\0");

    let mut avc1 = vec![0; 6];
    avc1.extend([0, 1]); // data reference index
    avc1.extend([0; 16]);
    avc1.extend((width as u16).to_be_bytes());
    avc1.extend((height as u16).to_be_bytes());
    avc1.extend(u32s(&[0x0048_0000, 0x0048_0000, 0]));
    avc1.extend([0, 1]); // frame count
    avc1.extend([0; 32]); // compressor name
    avc1.extend([0x00, 0x18, 0xff, 0xff]); // depth, pre_defined -1
    avc1.extend(boxed(b"avcC", avcc));

    let mut stsd = u32s(&[1]);
    stsd.extend(boxed(b"avc1", &avc1));
    let stbl = [
        full(b"stsd", 0, 0, &stsd),
        full(b"stts", 0, 0, &u32s(&[0])),
        full(b"stsc", 0, 0, &u32s(&[0])),
        full(b"stsz", 0, 0, &u32s(&[0, 0])),
        full(b"stco", 0, 0, &u32s(&[0])),
    ]
    .concat();
    let mut dref = u32s(&[1]);
    dref.extend(full(b"url ", 0, 1, &[]));
    let minf =
        [full(b"vmhd", 0, 1, &[0; 8]), boxed(b"dinf", &full(b"dref", 0, 0, &dref)), boxed(b"stbl", &stbl)].concat();
    let mdia = [full(b"mdhd", 0, 0, &mdhd), full(b"hdlr", 0, 0, &hdlr), boxed(b"minf", &minf)].concat();
    let trak = [full(b"tkhd", 0, 3, &tkhd), boxed(b"mdia", &mdia)].concat();
    let mvex = full(b"trex", 0, 0, &u32s(&[TRACK_ID, 1, 0, 0, 0]));
    let moov = [full(b"mvhd", 0, 0, &mvhd), boxed(b"trak", &trak), boxed(b"mvex", &mvex)].concat();
    boxed(b"moov", &moov)
}

/// The `moof` of one sample. Its `trun` data offset points just past the `mdat` header that
/// follows it.
fn moof(sequence: u32, sample: &Held, duration: u32) -> Vec<u8> {
    let flags = if sample.key { 0x0200_0000 } else { 0x0001_0000 };
    let tfhd = full(b"tfhd", 0, 0x02_0000, &u32s(&[TRACK_ID]));
    let tfdt = full(b"tfdt", 1, 0, &sample.time.to_be_bytes());
    // trun with data offset, duration, size and flags; the offset is patched below.
    let trun = full(b"trun", 0, 0x0701, &u32s(&[1, 0, duration, sample.data.len() as u32, flags]));
    let traf = boxed(b"traf", &[tfhd, tfdt, trun].concat());
    let mut out = boxed(b"moof", &[full(b"mfhd", 0, 0, &u32s(&[sequence])), traf].concat());
    let offset = (out.len() + 8) as u32;
    // The data offset is the trun's second field: 4 bytes of sample count before it, at the end
    // of the box minus duration, size and flags.
    let at = out.len() - 16;
    out[at..at + 4].copy_from_slice(&offset.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The top-level boxes of `data`: type and body.
    fn boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut out = Vec::new();
        let mut rest = data;
        while !rest.is_empty() {
            let size = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            out.push((rest[4..8].try_into().unwrap(), &rest[8..size]));
            rest = &rest[size..];
        }
        out
    }

    fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
        boxes(data).into_iter().find(|(k, _)| k == kind).map(|(_, b)| b).unwrap()
    }

    fn be32(data: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(data[at..at + 4].try_into().unwrap())
    }

    /// For each fragment: base media decode time, duration, sample flags, data.
    fn fragments(file: &[u8]) -> Vec<(u64, u32, u32, Vec<u8>)> {
        let top = boxes(file);
        let mut out = Vec::new();
        let mut i = 2;
        while i < top.len() {
            assert_eq!(&top[i].0, b"moof");
            assert_eq!(&top[i + 1].0, b"mdat");
            let traf = child(top[i].1, b"traf");
            let tfdt = child(traf, b"tfdt");
            let trun = child(traf, b"trun");
            assert_eq!(be32(trun, 4), 1);
            assert_eq!(be32(trun, 8) as usize, top[i].1.len() + 16);
            let time = u64::from_be_bytes(tfdt[4..12].try_into().unwrap());
            assert_eq!(be32(trun, 16) as usize, top[i + 1].1.len());
            out.push((time, be32(trun, 12), be32(trun, 20), top[i + 1].1.to_vec()));
            i += 2;
        }
        out
    }

    fn write(samples: &[(&[u8], bool, i64)]) -> Vec<u8> {
        let dir = tempfile_dir();
        let path = dir.join("out.mp4");
        let mut writer = Mp4Writer::create(&path, b"AVCC", 320, 240).unwrap();
        for (data, key, us) in samples {
            writer.push(data, *key, *us).unwrap();
        }
        let total = writer.finish().unwrap();
        let file = std::fs::read(&path).unwrap();
        assert_eq!(total, file.len() as u64);
        std::fs::remove_dir_all(&dir).unwrap();
        file
    }

    fn tempfile_dir() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "seiji-mp4-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn header_has_ftyp_then_moov_with_avcc() {
        let file = write(&[]);
        let top = boxes(&file);
        assert_eq!(top.len(), 2);
        assert_eq!(&top[0].0, b"ftyp");
        assert_eq!(&top[0].1[..4], b"isom");
        assert_eq!(&top[1].0, b"moov");
        let stsd = child(child(child(child(child(top[1].1, b"trak"), b"mdia"), b"minf"), b"stbl"), b"stsd");
        let avc1 = child(&stsd[8..], b"avc1");
        assert_eq!(u16::from_be_bytes([avc1[24], avc1[25]]), 320);
        assert_eq!(u16::from_be_bytes([avc1[26], avc1[27]]), 240);
        assert_eq!(child(&avc1[78..], b"avcC"), b"AVCC");
        let mdhd = child(child(child(top[1].1, b"trak"), b"mdia"), b"mdhd");
        assert_eq!(be32(mdhd, 12), TIMESCALE);
        assert!(boxes(top[1].1).iter().any(|(k, _)| k == b"mvex"));
    }

    #[test]
    fn create_fails_if_the_file_exists() {
        let dir = tempfile_dir();
        let path = dir.join("out.mp4");
        std::fs::write(&path, b"").unwrap();
        assert!(Mp4Writer::create(&path, b"AVCC", 2, 2).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_fragment_per_sample_with_durations_from_timestamps() {
        let t = 1_700_000_000_000_000;
        let file = write(&[(b"a", true, t), (b"bb", false, t + 40_000), (b"c", false, t + 50_000)]);
        let frags = fragments(&file);
        assert_eq!(
            frags,
            vec![
                (0, 3600, 0x0200_0000, b"a".to_vec()),
                (3600, 900, 0x0001_0000, b"bb".to_vec()),
                (4500, 900, 0x0001_0000, b"c".to_vec()),
            ]
        );
    }

    #[test]
    fn a_single_sample_lasts_one_thirtieth() {
        let frags = fragments(&write(&[(b"a", true, 5)]));
        assert_eq!(frags, vec![(0, DEFAULT_DURATION, 0x0200_0000, b"a".to_vec())]);
    }

    #[test]
    fn leading_non_keyframes_are_dropped() {
        let frags =
            fragments(&write(&[(b"x", false, 0), (b"y", false, 10_000), (b"k", true, 20_000), (b"z", false, 30_000)]));
        assert_eq!(frags.iter().map(|f| f.3.clone()).collect::<Vec<_>>(), vec![b"k".to_vec(), b"z".to_vec()]);
        assert_eq!(frags[0].0, 0);
        assert_eq!(frags[1].0, 900);
    }

    #[test]
    fn non_increasing_timestamps_get_one_millisecond() {
        let frags = fragments(&write(&[
            (b"a", true, 100_000),
            (b"b", false, 100_000),
            (b"c", false, 50_000),
            (b"d", false, 200_000),
        ]));
        assert_eq!(frags.iter().map(|f| f.0).collect::<Vec<_>>(), vec![0, 90, 180, 9000]);
        assert_eq!(frags.iter().map(|f| f.1).collect::<Vec<_>>(), vec![90, 90, 8820, 8820]);
    }

    #[test]
    fn bytes_counts_what_is_written() {
        let dir = tempfile_dir();
        let path = dir.join("out.mp4");
        let mut writer = Mp4Writer::create(&path, b"AVCC", 2, 2).unwrap();
        let head = writer.bytes();
        writer.push(b"a", true, 0).unwrap();
        assert_eq!(writer.bytes(), head);
        writer.push(b"b", false, 1000).unwrap();
        assert_eq!(writer.bytes(), std::fs::metadata(&path).unwrap().len());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
