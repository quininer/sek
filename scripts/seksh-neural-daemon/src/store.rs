use std::{ fs, io, path::{ Path, PathBuf } };
use std::collections::{ BTreeMap, HashMap };
use std::io::{ Read, Seek, SeekFrom, Write };
use anyhow::Context;
use jiff::{ Timestamp, tz::TimeZone };
use serde::{ Serialize, Deserialize };
use serde_bytes::ByteBuf;
use tracing::warn;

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

// Scan year logs in chronological order, pairing each End record with its Start record
// within the same file: a daemon run writes a single year file, so a command's records
// never span files. A Start left unpaired never completed and emits an event with no
// exit code. With `resume`, only records at or after the recorded offsets are processed.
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
            Some(offset) if offset > len => 0,
            Some(offset) => offset,
            None => 0,
        };
        file.seek(SeekFrom::Start(resume_at))?;

        let mut starts: HashMap<u64, StartRecord> = HashMap::new();
        let mut pos = resume_at;
        let mut lenbuf = [0; 4];
        let mut buf = Vec::new();

        loop {
            match file.read(&mut lenbuf) {
                Ok(0) => break,
                Ok(n) if n < 4 => {
                    warn!(year, pos, n, "truncated record length prefix");
                    break;
                }
                Ok(_) => {},
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            }

            let len = u32::from_le_bytes(lenbuf) as usize;
            buf.clear();
            buf.resize(len, 0);
            if let Err(err) = file.read_exact(&mut buf) {
                warn!(year, pos, ?err, "truncated record body");
                break;
            }

            let record: Record = match cbor4ii::serde::from_slice(&buf) {
                Ok(record) => record,
                Err(err) => {
                    warn!(year, pos, ?err, "corrupted record");
                    break;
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
                        });
                    }
                }
            }

            pos += 4 + len as u64;
        }

        // Starts never matched by an End never completed; emit them with no exit code
        let mut unmatched: Vec<StartRecord> = starts.into_values().collect();
        unmatched.sort_by_key(|start| start.time);
        for start in unmatched {
            on_event(Event {
                time: start.time,
                cwd: start.cwd.into_vec(),
                command: start.command.into(),
                code: None,
                selected: start.selected.is_some(),
            });
        }

        offsets.insert(year, len);
    }

    Ok(offsets)
}
