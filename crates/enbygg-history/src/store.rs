//! Files on disk.
//!
//! ```text
//! history/raw/2026-12-18.seg   readings and attribute changes, one file per UTC day
//! history/5m/2026-12.seg       5-minute statistics, one file per UTC month
//! history/1h/2026.seg          hourly statistics, one file per UTC year
//! ```
//!
//! The current file of each tier gets a block appended at every flush, holding all entities.
//! Once its period is over the file is sealed: rewritten with one block per entity and kind, so
//! a query reads one block per entity and file. Files are replaced by rename, never edited in
//! place, and a damaged tail (power cut mid-write) is cut off when enbygg starts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::codec::{self, HEADER, Header, Kind, MULTI, Reader};
use crate::model::{self, Attrs, Ms, Sample, Stat};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tier {
    Raw,
    FiveMin,
    Hour,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Raw, Tier::FiveMin, Tier::Hour];

    pub fn dir(self) -> &'static str {
        match self {
            Tier::Raw => "raw",
            Tier::FiveMin => "5m",
            Tier::Hour => "1h",
        }
    }

    /// The file a time belongs to.
    pub fn file_name(self, ts: Ms) -> String {
        let t = jiff::Timestamp::from_millisecond(ts).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        let d = t.to_zoned(jiff::tz::TimeZone::UTC).date();
        match self {
            Tier::Raw => format!("{:04}-{:02}-{:02}.seg", d.year(), d.month(), d.day()),
            Tier::FiveMin => format!("{:04}-{:02}.seg", d.year(), d.month()),
            Tier::Hour => format!("{:04}.seg", d.year()),
        }
    }

    /// The UTC period a file name covers: `[start, end)`.
    pub fn period(self, name: &str) -> Option<(Ms, Ms)> {
        let stem = name.strip_suffix(".seg")?;
        let parts: Vec<i16> = stem
            .split('-')
            .map(|p| p.parse().ok())
            .collect::<Option<_>>()?;
        let date = |y: i16, m: i8, d: i8| jiff::civil::date(y, m, d);
        let ms = |d: jiff::civil::Date| {
            d.to_zoned(jiff::tz::TimeZone::UTC)
                .ok()
                .map(|z| z.timestamp().as_millisecond())
        };
        let (start, end) = match (self, parts.as_slice()) {
            (Tier::Raw, [y, m, d]) => {
                let s = jiff::civil::Date::new(*y, i8::try_from(*m).ok()?, i8::try_from(*d).ok()?)
                    .ok()?;
                (s, s.tomorrow().ok()?)
            }
            (Tier::FiveMin, [y, m]) => {
                let s = jiff::civil::Date::new(*y, i8::try_from(*m).ok()?, 1).ok()?;
                (s, s.checked_add(jiff::Span::new().months(1)).ok()?)
            }
            (Tier::Hour, [y]) => (date(*y, 1, 1), date(y.checked_add(1)?, 1, 1)),
            _ => return None,
        };
        Some((ms(start)?, ms(end)?))
    }
}

#[derive(Debug, Clone)]
pub struct FileInfo {
    pub tier: Tier,
    pub path: PathBuf,
    pub name: String,
    pub start: Ms,
    pub end: Ms,
    pub size: u64,
}

/// A file's blocks: offset and header.
type Index = Arc<Vec<(u64, Header)>>;

/// One decoded entry.
#[derive(Debug, Clone)]
pub enum Entry {
    Samples(u32, Vec<Sample>),
    Attrs(u32, Vec<Attrs>),
    Stats(u32, Vec<Stat>),
}

impl Entry {
    fn series(&self) -> u32 {
        match self {
            Entry::Samples(s, _) | Entry::Attrs(s, _) | Entry::Stats(s, _) => *s,
        }
    }
}

pub struct Store {
    root: PathBuf,
    index: Mutex<HashMap<PathBuf, (u64, Index)>>,
}

impl Store {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            index: Mutex::new(HashMap::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn files(&self, tier: Tier) -> Vec<FileInfo> {
        let dir = self.root.join(tier.dir());
        let mut out: Vec<FileInfo> = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let (start, end) = tier.period(&name)?;
                let size = e.metadata().ok()?.len();
                Some(FileInfo {
                    tier,
                    path: e.path(),
                    name,
                    start,
                    end,
                    size,
                })
            })
            .collect();
        out.sort_by_key(|f| f.start);
        out
    }

    pub fn total_size(&self) -> u64 {
        Tier::ALL
            .iter()
            .flat_map(|t| self.files(*t))
            .map(|f| f.size)
            .sum()
    }

    /// Cut every file back to its last good block. Run once at start.
    pub fn repair(&self) {
        for tier in Tier::ALL {
            for f in self.files(tier) {
                let Ok(bytes) = fs::read(&f.path) else {
                    continue;
                };
                let (_, good) = codec::blocks(&bytes);
                if good < bytes.len() {
                    tracing::warn!(
                        "history: {}: cutting off {} damaged bytes at the end (an interrupted write)",
                        f.path.display(),
                        bytes.len() - good
                    );
                    if let Ok(file) = OpenOptions::new().write(true).open(&f.path) {
                        let _ = file.set_len(good as u64);
                        let _ = file.sync_all();
                    }
                }
            }
        }
    }

    /// Append blocks to a tier's file for `ts`.
    pub fn append(&self, tier: Tier, ts: Ms, blocks: &[u8]) -> io::Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }
        let dir = self.root.join(tier.dir());
        fs::create_dir_all(&dir)?;
        let path = dir.join(tier.file_name(ts));
        let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
        f.write_all(blocks)?;
        f.sync_data()
    }

    /// The earliest time any block in a file holds.
    pub fn first_ts(&self, path: &Path) -> Option<Ms> {
        self.index_of(path)
            .ok()?
            .iter()
            .map(|(_, h)| h.first_ts)
            .min()
    }

    fn index_of(&self, path: &Path) -> io::Result<Index> {
        let len = fs::metadata(path)?.len();
        if let Some((l, idx)) = self.index.lock().get(path)
            && *l == len
        {
            return Ok(idx.clone());
        }
        let mut f = File::open(path)?;
        let mut out = Vec::new();
        let mut at = 0u64;
        let mut head = [0u8; HEADER];
        while at + HEADER as u64 <= len {
            f.seek(SeekFrom::Start(at))?;
            f.read_exact(&mut head)?;
            let Some(h) = Header::read(&head) else { break };
            out.push((at, h));
            at += HEADER as u64 + u64::from(h.len);
        }
        let idx = Arc::new(out);
        self.index
            .lock()
            .insert(path.to_path_buf(), (len, idx.clone()));
        Ok(idx)
    }

    /// The entries in a file of the given kind, for the given series (all when `None`), from
    /// blocks overlapping `[from, to]`.
    pub fn read(
        &self,
        path: &Path,
        kind: Kind,
        series: Option<&HashSet<u32>>,
        from: Ms,
        to: Ms,
    ) -> Vec<Entry> {
        let Ok(idx) = self.index_of(path) else {
            return Vec::new();
        };
        let Ok(mut f) = File::open(path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut buf = Vec::new();
        for (at, h) in idx.iter() {
            if h.kind != kind || h.last_ts < from || h.first_ts > to {
                continue;
            }
            if h.series != MULTI && series.is_some_and(|s| !s.contains(&h.series)) {
                continue;
            }
            buf.resize(h.len as usize, 0);
            if f.seek(SeekFrom::Start(at + HEADER as u64)).is_err()
                || f.read_exact(&mut buf).is_err()
            {
                break;
            }
            if codec::crc32(&buf) != h.crc {
                tracing::warn!("history: {}: skipping a damaged block", path.display());
                continue;
            }
            out.extend(
                decode(kind, &buf)
                    .into_iter()
                    .filter(|e| series.is_none_or(|s| s.contains(&e.series()))),
            );
        }
        out
    }

    /// The newest entry of each wanted series in a file, at or before `before`: one block per
    /// series in a sealed file.
    pub fn last_before(
        &self,
        path: &Path,
        kind: Kind,
        series: &HashSet<u32>,
        before: Ms,
    ) -> Vec<Entry> {
        self.read(path, kind, Some(series), Ms::MIN, before)
    }

    /// Rewrite a closed file with one sealed block per series and kind, keeping only the series
    /// `keep` accepts. Deletes the file when nothing is left. Returns the new size.
    pub fn seal(&self, path: &Path, keep: &dyn Fn(u32) -> bool) -> io::Result<u64> {
        let bytes = fs::read(path)?;
        let (blocks, _) = codec::blocks(&bytes);
        let mut samples: BTreeMap<u32, Vec<Sample>> = BTreeMap::new();
        let mut attrs: BTreeMap<u32, Vec<Attrs>> = BTreeMap::new();
        let mut stats: BTreeMap<u32, Vec<Stat>> = BTreeMap::new();
        for (at, h) in &blocks {
            let payload = &bytes[at + HEADER..at + HEADER + h.len as usize];
            for e in decode(h.kind, payload) {
                if !keep(e.series()) {
                    continue;
                }
                match e {
                    Entry::Samples(s, v) => samples.entry(s).or_default().extend(v),
                    Entry::Attrs(s, v) => attrs.entry(s).or_default().extend(v),
                    Entry::Stats(s, v) => stats.entry(s).or_default().extend(v),
                }
            }
        }
        let mut out = Vec::new();
        for (s, mut v) in samples {
            v.sort_by_key(|x| x.ts);
            v.dedup_by(|b, a| a.ts == b.ts && a.val == b.val);
            let (first, last) = (v[0].ts, v[v.len() - 1].ts);
            out.extend(entry_block(Kind::Samples, true, s, first, last, |b| {
                model::put_samples(b, s, &v);
            }));
        }
        for (s, mut v) in attrs {
            v.sort_by_key(|x| x.ts);
            let (first, last) = (v[0].ts, v[v.len() - 1].ts);
            out.extend(entry_block(Kind::Attrs, true, s, first, last, |b| {
                model::put_attrs(b, s, &v);
            }));
        }
        for (s, mut v) in stats {
            v.sort_by_key(|x| x.start);
            // A period written twice (after a restart) keeps its newest record.
            v.reverse();
            v.dedup_by_key(|x| x.start);
            v.reverse();
            let (first, last) = (v[0].start, v[v.len() - 1].start);
            out.extend(entry_block(Kind::Stats, true, s, first, last, |b| {
                model::put_stats(b, s, &v);
            }));
        }
        self.index.lock().remove(path);
        if out.is_empty() {
            fs::remove_file(path)?;
            return Ok(0);
        }
        let tmp = path.with_extension("seg.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&out)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(out.len() as u64)
    }

    /// The series a file holds data for.
    pub fn series_in(&self, path: &Path) -> HashSet<u32> {
        let Ok(idx) = self.index_of(path) else {
            return HashSet::new();
        };
        let mut out: HashSet<u32> = idx
            .iter()
            .map(|(_, h)| h.series)
            .filter(|s| *s != MULTI)
            .collect();
        if idx.iter().any(|(_, h)| h.series == MULTI) {
            for kind in [Kind::Samples, Kind::Attrs, Kind::Stats] {
                out.extend(
                    self.read(path, kind, None, Ms::MIN, Ms::MAX)
                        .iter()
                        .map(Entry::series),
                );
            }
        }
        out
    }

    /// Whether a file has been sealed (its first block says so).
    pub fn is_sealed(&self, path: &Path) -> bool {
        self.index_of(path)
            .ok()
            .and_then(|i| i.first().map(|(_, h)| h.sealed))
            .unwrap_or(false)
    }

    pub fn delete(&self, path: &Path) -> io::Result<()> {
        self.index.lock().remove(path);
        fs::remove_file(path)
    }
}

/// A block of one entry (sealed files) built by `f`.
fn entry_block(
    kind: Kind,
    sealed: bool,
    series: u32,
    first: Ms,
    last: Ms,
    f: impl FnOnce(&mut Vec<u8>),
) -> Vec<u8> {
    let mut entry = Vec::new();
    f(&mut entry);
    let mut payload = Vec::with_capacity(entry.len() + 4);
    codec::put_bytes(&mut payload, &entry);
    codec::block(kind, sealed, series, first, last, &payload)
}

/// A block of several entries (a flush), each already encoded.
pub fn multi_block(kind: Kind, first: Ms, last: Ms, entries: &[Vec<u8>]) -> Vec<u8> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut payload = Vec::new();
    for e in entries {
        codec::put_bytes(&mut payload, e);
    }
    codec::block(kind, false, MULTI, first, last, &payload)
}

/// The entries of a payload. Damaged entries end the list.
pub fn decode(kind: Kind, payload: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut r = Reader::new(payload);
    while !r.done() {
        let Some(bytes) = r.bytes() else { break };
        let mut er = Reader::new(bytes);
        let e = match kind {
            Kind::Samples => model::read_samples(&mut er).map(|(s, v)| Entry::Samples(s, v)),
            Kind::Attrs => model::read_attrs(&mut er).map(|(s, v)| Entry::Attrs(s, v)),
            Kind::Stats => model::read_stats(&mut er).map(|(s, v)| Entry::Stats(s, v)),
        };
        match e {
            Some(e) => out.push(e),
            None => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Val;

    #[test]
    fn file_names_and_periods() {
        let ts = 1_766_102_400_000; // 2025-12-19T00:00:00Z
        assert_eq!(Tier::Raw.file_name(ts), "2025-12-19.seg");
        assert_eq!(Tier::FiveMin.file_name(ts), "2025-12.seg");
        assert_eq!(Tier::Hour.file_name(ts), "2025.seg");
        assert_eq!(
            Tier::Raw.period("2025-12-19.seg"),
            Some((ts, ts + 86_400_000))
        );
        let (s, e) = Tier::FiveMin.period("2025-12.seg").unwrap();
        assert_eq!((e - s) / 86_400_000, 31);
        assert_eq!(Tier::Hour.period("x.seg"), None);
    }

    #[test]
    fn append_read_seal() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let t0 = 1_766_102_400_000;
        for flush in 0..3i64 {
            let mut entries = Vec::new();
            for series in 0..4u32 {
                let mut e = Vec::new();
                let samples: Vec<Sample> = (0..5)
                    .map(|i| Sample {
                        ts: t0 + flush * 60_000 + i * 10_000,
                        val: Val::Num(f64::from(series) + f64::from(i as i32) / 10.0),
                    })
                    .collect();
                model::put_samples(&mut e, series, &samples);
                entries.push(e);
            }
            let b = multi_block(
                Kind::Samples,
                t0 + flush * 60_000,
                t0 + flush * 60_000 + 40_000,
                &entries,
            );
            store.append(Tier::Raw, t0, &b).unwrap();
        }
        let path = dir.path().join("raw/2025-12-19.seg");
        let want: HashSet<u32> = [2].into();
        let got = store.read(&path, Kind::Samples, Some(&want), t0, t0 + 86_400_000);
        let n: usize = got
            .iter()
            .map(|e| match e {
                Entry::Samples(_, v) => v.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(n, 15);
        assert!(!store.is_sealed(&path));
        let before = fs::metadata(&path).unwrap().len();
        let after = store.seal(&path, &|s| s != 3).unwrap();
        assert!(after < before, "{after} < {before}");
        assert!(store.is_sealed(&path));
        let all = store.read(&path, Kind::Samples, None, t0, t0 + 86_400_000);
        assert_eq!(all.len(), 3, "series 3 dropped, one block per series");
        let Entry::Samples(1, v) = &all[1] else {
            panic!()
        };
        assert_eq!(v.len(), 15);
        assert!(v.windows(2).all(|w| w[0].ts < w[1].ts));

        // A torn write is cut off at start.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"EB\x01garbage").unwrap();
        store.repair();
        assert_eq!(fs::metadata(&path).unwrap().len(), after);
    }
}
