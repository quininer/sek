use std::{ fs, io, path::{ Path, PathBuf }, sync::Arc };
use std::collections::{ BTreeMap, HashMap };
use std::io::{ Read, Seek, SeekFrom, Write };
use anyhow::Context;
use jiff::{ Timestamp, tz::TimeZone };
use serde::{ Serialize, Deserialize };
use serde_bytes::ByteBuf;
use tracing::{debug, warn};

use sek_protocol::AcceptSource;
use crate::stats::Event;

#[derive(Serialize, Deserialize, Debug)]
pub enum Record {
    Start(StartRecord),
    End(EndRecord),
}

impl Record {
    pub fn time(&self) -> Timestamp {
        match self {
            Record::Start(record) => record.time,
            Record::End(record) => record.time,
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct StartRecord {
    pub session_id: String,
    pub time: Timestamp,
    pub cwd: ByteBuf,
    pub command: String,
    pub selected: Option<AcceptSource>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct EndRecord {
    pub time: Timestamp,
    pub code: i32,
    pub duration: u64,
    // log file length before the corresponding Start record
    pub start_offset: u64,
}

pub struct HistoryStore {
    tz: TimeZone,
    file: fs::File,
    checkpoint: fs::File,
    // current length of the log file; the daemon is the only writer
    len: u64,
    // the year file is fixed at open time on purpose: a command's Start and
    // End records never span files, which is what makes scan's offset
    // pairing sound. If rollover is ever implemented, scan must carry
    // unpaired Starts across year boundaries.
    year: i32,
    last_time: Option<Timestamp>,
}

impl HistoryStore {
    pub fn open(dir: PathBuf) -> anyhow::Result<Self> {
        fs::create_dir_all(&dir)
            .with_context(|| format!("create history dir {}", dir.display()))?;

        let tz = TimeZone::UTC;
        let year = Timestamp::now().to_zoned_datetime(tz.clone()).date().year();
        let (file, checkpoint) = Self::open_year(&dir, year)?;
        let len = file.metadata()?.len();

        Ok(Self {
            tz,
            file, checkpoint,
            len,
            year: year as i32,
            last_time: None,
        })
    }

    // current log file's (year, length); advances saved offsets on a daily save
    pub fn position(&self) -> (i32, u64) {
        (self.year, self.len)
    }

    // Append a record and return its offset in the log file
    pub fn append(&mut self, record: &Record) -> anyhow::Result<u64> {
        let day = record.time().to_zoned_datetime(self.tz.clone()).date();

        let offset = self.len;

        // Write a checkpoint before the first record after startup or on a date change
        if self.last_time.map(|time| time.to_zoned_datetime(self.tz.clone()).date()) != Some(day) {
            self.checkpoint
                .write_all(&offset.to_le_bytes())
                .context("write checkpoint failed")?;
        }

        let mut payload = Vec::new();
        cbor4ii::serde::to_writer(&mut payload, record)
            .map_err(|err| anyhow::anyhow!("{err}"))?;

        // single write so length prefix and payload land together
        let mut buf = Vec::with_capacity(4 + payload.len());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&payload);

        self.file.write_all(&buf).context("write history failed")?;
        self.len += buf.len() as u64;
        self.last_time = Some(record.time());

        Ok(offset)
    }

    fn open_year(dir: &Path, year: i16) -> anyhow::Result<(fs::File, fs::File)> {
        let log = dir.join(format!("{year}.log"));
        let checkpoint = dir.join(format!("{year}.checkpoint"));

        let file = open_append(&log)?;
        let checkpoint = open_append(&checkpoint)?;

        Ok((file, checkpoint))
    }
}

fn open_append(path: &Path) -> anyhow::Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {} failed", path.display()))
}

// a record larger than this is a corrupted length prefix: the stream is
// desynchronized and the rest of the file cannot be trusted
const MAX_RECORD: usize = 64 * 1024 * 1024;

// Scan year logs in chronological order, pairing each End record with its Start record
// within the same file: a daemon run writes a single year file, so a command's records
// never span files — except across a year boundary, where the End lands in the new
// file and the Start in the old one; such an End stays unmatched and is dropped.
// A Start left unpaired at EOF never completed: a full scan counts it as an orphan
// with no exit code; an incremental scan runs while the daemon is live, where the
// command is most likely still running and its live EndExecute observes the
// completion, so emitting here as well would double-count it.
// Corrupted or partially written records are skipped so a damaged file cannot
// freeze the scan. With `resume`, only records at or after the recorded offsets
// are processed, and the returned offset is the position actually consumed, so
// records appended during the scan are never observed twice.
pub fn scan(
    dir: &Path,
    resume: Option<&BTreeMap<i32, u64>>,
    mut on_event: impl FnMut(Event),
) -> anyhow::Result<BTreeMap<i32, u64>> {
    let mut years: Vec<i32> = Vec::new();

    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if path.extension().is_some_and(|ext| ext == "log")
            && let Ok(year) = name.parse()
        {
            years.push(year);
        }
    }
    years.sort_unstable();

    let mut offsets = BTreeMap::new();

    for year in years {
        let path = dir.join(format!("{year}.log"));
        let mut file = fs::File::open(&path)?;
        let len = file.metadata()?.len();
        // A recorded offset beyond the file length means the file was truncated
        // or replaced since the last scan; rescan it from the start.
        let resume_at = match resume.and_then(|offsets| offsets.get(&year).copied()) {
            Some(offset) if offset > len => {
                // the file was truncated or replaced externally; rescan from
                // the start. The cached stats are NOT reset, so every record
                // will be observed a second time — rebuild the cache
                // (--import) to recover clean counts.
                warn!(year, offset, len, "log truncated; rescanning from start, counts will double unless stats are rebuilt");
                0
            },
            Some(offset) => offset,
            None => 0,
        };
        file.seek(SeekFrom::Start(resume_at))?;

        let mut starts: HashMap<u64, StartRecord> = HashMap::new();
        let mut pos = resume_at;
        let mut lenbuf = [0; 4];
        let mut buf = Vec::new();
        let mut skip_to_eof = false;

        loop {
            match file.read(&mut lenbuf) {
                Ok(0) => break,
                Ok(n) if n < 4 => {
                    // a partial length prefix cannot be skipped; let the
                    // offset fall to EOF so the scan does not freeze on it
                    warn!(year, pos, n, "truncated record length prefix");
                    skip_to_eof = true;
                    break;
                }
                Ok(_) => {},
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            }

            let len = u32::from_le_bytes(lenbuf) as usize;
            if len > MAX_RECORD {
                warn!(year, pos, len, "record length out of range");
                skip_to_eof = true;
                break;
            }
            buf.clear();
            buf.resize(len, 0);
            if let Err(err) = file.read_exact(&mut buf) {
                // the declared length is known: skip past the partial record
                // so a crash-truncated file does not freeze the scan
                warn!(year, pos, ?err, "truncated record body; skipping it");
                pos += 4 + len as u64;
                continue;
            }

            let record: Record = match cbor4ii::serde::from_slice(&buf) {
                Ok(record) => record,
                Err(err) => {
                    warn!(year, pos, ?err, "corrupted record; skipping it");
                    pos += 4 + len as u64;
                    continue;
                }
            };

            match record {
                Record::Start(start) => {
                    starts.insert(pos, start);
                }
                Record::End(end) => {
                    if let Some(start) = starts.remove(&end.start_offset) {
                        on_event(Event {
                            time: end.time,
                            cwd: start.cwd.into_vec(),
                            command: start.command.into(),
                            code: Some(end.code),
                            selected: start.selected.is_some(),
                            session: Some(Arc::from(start.session_id.as_str())),
                        });
                    } else if end.start_offset >= resume_at {
                        // the Start should have been inside this scan's
                        // window but isn't: a corrupted or skipped record
                        warn!(year, start_offset = end.start_offset,
                            "end record without a matching start");
                    } else {
                        // the Start was consumed by an earlier scan; the
                        // live observe already counted this completion, or
                        // the pair spans a year boundary
                        debug!(year, start_offset = end.start_offset,
                            "end record without a matching start");
                    }
                }
            }

            pos += 4 + len as u64;
        }

        // A Start left unpaired at EOF never completed. A full scan counts
        // it as an orphan with no exit code; an incremental scan runs while
        // the daemon is live, where the command is most likely still running
        // and its live EndExecute will observe the completion — emitting here
        // as well would count the execution twice. The cost is that an orphan
        // seen only in an incremental window goes uncounted.
        if resume.is_none() {
            let mut unmatched: Vec<StartRecord> = starts.into_values().collect();
            unmatched.sort_by_key(|start| start.time);
            for start in unmatched {
                on_event(Event {
                    time: start.time,
                    cwd: start.cwd.into_vec(),
                    command: start.command.into(),
                    code: None,
                    selected: start.selected.is_some(),
                    session: Some(Arc::from(start.session_id.as_str())),
                });
            }
        }

        // the consumed position, clamped to the real end of file: skipping
        // a truncated or corrupted record pushes `pos` past the actual EOF,
        // and an offset beyond it would trigger the "truncated file" branch
        // (full rescan with a non-empty cache) on every restart, doubling
        // the counts without bound. An unrecoverable prefix or an
        // out-of-range length skips the file to EOF instead
        let eof = file.metadata()?.len();
        let consumed = if skip_to_eof { eof } else { pos.min(eof) };
        offsets.insert(year, consumed);
    }

    Ok(offsets)
}
