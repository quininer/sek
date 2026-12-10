use std::{ fs, io, env, cmp, collections::HashMap, sync::Arc, sync::atomic::{ AtomicBool, AtomicI64, Ordering } };
use std::path::{ Path, PathBuf };
use anyhow::Context;
use argh::FromArgs;
use tokio::runtime;
use tokio::io::{ AsyncReadExt, AsyncWriteExt };
use tokio::net::{ UnixListener, UnixStream };
use tokio::sync::RwLock;
use tracing::{ info, warn };
use directories::ProjectDirs;
use jiff::Timestamp;
use serde::Deserialize;
use sek_protocol::{ FILENAME, RequestId, AcceptSource, ClientMessage, ServerMessage, ClientMessageData, ServerMessageData };

use crate::model::Lr;
use crate::queue::HistoryQueue;
use crate::stats::{ CommandStats, Event, QueryContext, Stats, similarity, RECENT_LIMIT };
use crate::store::{ EndRecord, HistoryStore, Record, StartRecord };

mod linkedlist;
mod model;
mod queue;
mod stats;
mod store;
mod trainer;

const DEFAULT_QUEUE_CAPACITY: usize = 4096;
const QUEUE_CAPACITY_ENV: &str = "SEK_NEURAL_QUEUE_CAPACITY";
const CANDIDATE_LIMIT: usize = 4096;
// how strongly recency outweighs the ranking score when the prefix is empty
const STALE_FAILURE_SECONDS: f64 = 3600.0;
const FAILURE_PENALTY: f32 = 2.0;
// a correction candidate must be at least this similar to the failed
// command; the model then picks among those
const FIX_SIM_THRESHOLD: f32 = 0.5;
// heuristic blend weights: freq + recency + sim + 4 * session transition
const HEUR_TRANS_WEIGHT: f32 = 4.0;
const TAU_REC_MS: f64 = 14.0 * 86_400_000.0;
// reciprocal-rank-fusion constant
const RRF_K: f32 = 60.0;
// persist stats at most once per this many seconds of message time
const SAVE_INTERVAL_SECONDS: i64 = 24 * 60 * 60;

#[derive(FromArgs)]
/// Neural command history daemon.
struct Options {
    /// import external command history from a JSON file and retrain
    #[argh(option)]
    import: Option<PathBuf>,

    /// print version and git commit, then exit
    #[argh(switch, short = 'V')]
    version: bool,
}

fn main() -> anyhow::Result<()> {
    let options: Options = argh::from_env();
    
    if options.version {
        println!("{} {} ({})", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"), env!("GIT_COMMIT"));
        return Ok(());
    }

    tracing_subscriber::fmt::init();

    let projdir = ProjectDirs::from("", "", "sek")
        .context("Unable to retrieve project path from system")?;

    if let Some(file) = options.import.as_ref() {
        return import(&projdir, file);
    }    

    let path = if let Some(path) = env::var_os("SEK_IPC_PATH") {
        path.into()
    } else {
        projdir.runtime_dir()
            .unwrap_or_else(|| projdir.data_local_dir())
            .join(FILENAME)
    };

    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }

    fs::remove_file(&path)
        .or_else(|err| if err.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err)
        })?;

    let rt = runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;

    rt.block_on(daemon(&projdir, &path))
}

#[derive(Deserialize)]
struct ImportEntry {
    time: Timestamp,
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    code: Option<i32>,
}

// a rough "is the daemon running" check: its IPC socket file exists
fn socket_live(projdir: &ProjectDirs) -> bool {
    let path = if let Some(path) = env::var_os("SEK_IPC_PATH") {
        path.into()
    } else {
        projdir.runtime_dir()
            .unwrap_or_else(|| projdir.data_local_dir())
            .join(FILENAME)
    };
    path.exists()
}

// Import external command history into the model and stats; the log is untouched
fn import(projdir: &ProjectDirs, file: &Path) -> anyhow::Result<()> {
    let data = fs::read(file)
        .with_context(|| format!("read {}", file.display()))?;
    let mut entries: Vec<ImportEntry> = serde_json::from_slice(&data)
        .with_context(|| format!("parse {}", file.display()))?;

    let history_dir = projdir.data_local_dir().join("history");
    fs::create_dir_all(&history_dir)?;
    let cache_dir = projdir.cache_dir().join("history");
    fs::create_dir_all(&cache_dir)?;

    let count = entries.len();
    entries.sort_by_key(|entry| entry.time);

    let events = entries.into_iter()
        .map(|entry| Event {
            time: entry.time,
            cwd: entry.cwd.unwrap_or_default().into_bytes(),
            command: entry.command.into(),
            code: entry.code,
            selected: false,
            session: None,
        })
        .collect();

    info!(count, "importing entries");
    // the import replaces the cache wholesale; a daemon still running from
    // an earlier session would overwrite it again on its next save or train
    if socket_live(projdir) {
        warn!("a daemon appears to be running; stop it before importing or the cache will be overwritten");
    }
    trainer::rebuild(&history_dir, &cache_dir, events)?;

    Ok(())
}

struct State {
    history_dir: PathBuf,
    cache_dir: PathBuf,
    store: HistoryStore,
    queue: HistoryQueue,
    index: Stats,
    model: Option<Lr>,
}

async fn daemon(projdir: &ProjectDirs, path: &Path) -> anyhow::Result<()> {
    info!(?path, "listen neural daemon");

    let history_dir = projdir.data_local_dir().join("history");
    let cache_dir = projdir.cache_dir().join("history");
    fs::create_dir_all(&cache_dir)?;
    let store = HistoryStore::open(history_dir.clone())?;

    let index = Stats::open(&cache_dir, &history_dir)?;
    let model = match Lr::load(&cache_dir.join("model.bin")) {
        Ok(model) => Some(model),
        // a stale or corrupt model degrades to heuristic-only ranking;
        // say so, or a version bump looks like a silent regression
        Err(err) => {
            warn!(?err, "model load failed; ranking heuristic-only until the next training");
            None
        }
    };

    let capacity = env::var(QUEUE_CAPACITY_ENV).ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_QUEUE_CAPACITY);

    let state = Arc::new(RwLock::new(State {
        history_dir,
        cache_dir,
        store,
        queue: HistoryQueue::new(capacity),
        index,
        model,
    }));

    let last_save = Arc::new(AtomicI64::new(Timestamp::now().as_second()));
    let training = Arc::new(AtomicBool::new(false));

    let listener = UnixListener::bind(path)
        .context("listen failed")?;

    loop {
        let accepted = listener.accept().await?;
        let (mut stream, _) = accepted;
        let state = state.clone();
        let last_save = last_save.clone();
        let training = training.clone();
        tokio::spawn(async move {
            let mut recvbuf = Vec::new();
            let mut sendbuf = Vec::new();

            let mut session = match Session::handshake(
                &mut stream,
                &mut sendbuf,
                &mut recvbuf
            ).await {
                Ok(session) => session,
                Err(err) => {
                    warn!(?err, "handshake failed");
                    return;
                }
            };
            if let Err(err) = handle(
                state,
                last_save,
                training,
                stream,
                &mut session,
                &mut sendbuf,
                &mut recvbuf,
            ).await {
                warn!(session_id=%session.session_id, ?err, "session is down");
            }
        });
    }
}

struct Session {
    session_id: Arc<str>,
    cwd: Vec<u8>,
    envs: Vec<(Vec<u8>, Vec<u8>)>,
    running: HashMap<RequestId, Running>,
}

struct Running {
    time: Timestamp,
    cwd: Vec<u8>,
    command: Arc<str>,
    selected: Option<AcceptSource>,
    start_offset: u64,
}

impl Session {
    async fn handshake(
        stream: &mut UnixStream,
        sendbuf: &mut Vec<u8>,
        recvbuf: &mut Vec<u8>,
    ) -> anyhow::Result<Session> {
        let ucred = stream.peer_cred()?;
        let uid = unsafe { libc::getuid() };

        if ucred.uid() != uid {
            anyhow::bail!("ipc authentication failed: {} != {}", ucred.uid(), uid);
        }

        let msg = recv_msg(stream, recvbuf).await?;
        let ClientMessageData::ClientHello { version, cwd, envs } = msg.data
            else {
                anyhow::bail!("bad handshake message");
            };

        info!(?version, "handshake ok");

        send_msg(
            stream,
            sendbuf,
            Some(msg.request_id),
            ServerMessageData::ServerHello {
                version: concat!(env!("CARGO_PKG_NAME"), "-", env!("CARGO_PKG_VERSION"))
            }
        ).await?;

        let session_id: Arc<str> = format!(
            "{}-{}",
            ucred.pid().unwrap_or_default(),
            msg.time.as_millisecond(),
        ).into();

        Ok(Session {
            session_id,
            cwd: cwd.to_vec(),
            envs: envs.into_iter()
                .map(|(k ,v)| ((&**k).into(), (&**v).into()))
                .collect(),
            running: HashMap::new(),
        })
    }
}

// heuristic score: log frequency + recency decay + similarity to recent
// commands + session transition probability (weights tuned on real history);
// the caller passes the stats the prefix scan already resolved
fn heur_score(
    index: &Stats,
    name: &str,
    stats: &CommandStats,
    ctx: &QueryContext<'_>,
) -> f32 {
    let freq = ((1.0 + stats.count as f64).ln()
        / (1.0 + index.max_occurrences as f64).ln().max(1e-9)) as f32;
    let dt = (ctx.now - stats.last_run).as_millis().max(0) as f64;
    let rec = (-dt / TAU_REC_MS).exp() as f32;
    let sim = similarity(name, ctx);
    let trans = ctx.recent[..ctx.recent.len().min(RECENT_LIMIT)].iter()
        .map(|prev| index.trans_ratio(name, prev))
        .fold(0.0, f32::max);
    freq + rec + sim + HEUR_TRANS_WEIGHT * trans
}

// remainder length for the tie-break: a prefix that matches nothing
// (whitespace-only input) falls back to the full name length instead of
// underflowing the subtraction
fn remainder_len(name: &str, command: &str) -> usize {
    name.strip_prefix(command).map_or(name.len(), str::len)
}

// Rank candidates for a prefix query by reciprocal-rank fusion of the
// heuristic and model rankings; ties break on prefix quality (exact match
// first, then shorter remainder), then last run descending. An empty query
// is the model's next-command prediction when a model exists (it learns the
// failure-correction behaviour from history); without one it is plain
// last-run order.
fn recommend<'a>(state: &'a State, session: &Session, command: &'a str, num: usize) -> Vec<&'a str> {
    if num == 0 {
        return Vec::new();
    }
    if state.model.is_none() && command.trim().is_empty() && !state.queue.is_empty() {
        // with no model yet, an empty query shows the session queue's most
        // recent commands — the freshest session-local signal; the indexed
        // path below would rank by global statistics alone
        let matches = state.queue.prefix_matches(command, num);
        if !matches.is_empty() {
            return matches;
        }
        // the queue holds only argless commands (no suggestion value):
        // fall through to the index
    }

    let recent: Vec<&str> = state.queue.recent_with_args(RECENT_LIMIT);
    let ctx = QueryContext {
        now: Timestamp::now(),
        cwd: &session.cwd,
        recent: &recent,
    };

    let empty = command.trim().is_empty();
    struct Candidate<'a> {
        name: &'a str,
        heur: f32,
        model: f32,
        last_run: Timestamp,
        failed: bool,
        success: u32,
        fail_sim: f32,
        fused: f32,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    // an empty prefix matches everything: take the candidates by recency,
    // not the lexicographic prefix-scan order
    let scanned: Box<dyn Iterator<Item = (&'a str, &'a CommandStats)>> = if empty {
        Box::new(state.index.most_recent(CANDIDATE_LIMIT))
    } else {
        Box::new(state.index.prefix(command, CANDIDATE_LIMIT))
    };
    for (name, stats) in scanned {
        // an empty query skips the heuristic score: with a model the
        // fail_sim feature carries the correction signal for the failure
        // gate below; without one the order is pure recency
        let (score, model_score, fail_sim) = if empty {
            let (model_score, fail_sim) = state.model.as_ref()
                .map_or((0.0, 0.0), |model| {
                    let feats = state.index.features(name, &ctx);
                    (model.score(&feats), feats.fail_sim)
                });
            (0.0, model_score, fail_sim)
        } else {
            let mut score = heur_score(&state.index, name, stats, &ctx);
            // an abandoned failure (latest run failed, not retried since)
            // is stale noise
            if stats.last_failure == Some(stats.last_run)
                && (ctx.now - stats.last_run).as_millis_f64() > STALE_FAILURE_SECONDS * 1000.0
            {
                score -= FAILURE_PENALTY;
            }
            let model_score = state.model.as_ref()
                .map_or(0.0, |model| model.score(&state.index.features(name, &ctx)));
            (score, model_score, 0.0)
        };
        candidates.push(Candidate {
            name,
            heur: score,
            model: model_score,
            last_run: stats.last_run,
            failed: stats.last_failure == Some(stats.last_run),
            success: stats.success,
            fail_sim,
            fused: 0.0,
        });
    }

    if candidates.is_empty() {
        // the index has nothing for this prefix (fresh install, or a cache
        // being rebuilt); fall back to the session queue
        return state.queue.prefix_matches(command, num);
    }

    let mut order: Vec<usize> = (0..candidates.len()).collect();
    if empty {
        // history-recall base: newest first — the up-arrow lands on the
        // last command
        order.sort_by(|&a, &b| {
            let (x, y) = (&candidates[a], &candidates[b]);
            y.last_run.cmp(&x.last_run).then(x.name.cmp(y.name))
        });
        // with a model, a command that just failed without ever succeeding
        // is the "fix it" moment: lift the model's best correction — the
        // highest-scoring candidate that shares tokens with the failed
        // anchor (fail_sim > 0) and has not itself failed last. The model's
        // fail_sim × exit weights decide what a good correction is, and the
        // directory context is a learned feature rather than a hard filter.
        // Without a model, plain recency stands
        if let Some(&anchor) = order.first()
            && state.model.is_some()
            && candidates[anchor].failed
            && candidates[anchor].success == 0
        {
            let best = order.iter().copied()
                .filter(|&i| i != anchor
                    && !candidates[i].failed
                    && candidates[i].fail_sim >= FIX_SIM_THRESHOLD)
                .max_by(|&x, &y| {
                    candidates[x].model.partial_cmp(&candidates[y].model)
                        .unwrap_or(cmp::Ordering::Equal)
                });
            if let Some(fix) = best {
                let pos = order.iter().position(|&i| i == fix).unwrap();
                order.remove(pos);
                let anchor = order.remove(0);
                order.insert(0, fix);
                order.insert(1, anchor);
            }
        }
    } else {
        // prefix query: RRF fusion of the heuristic and model rankings;
        // without a model the second ranking would be a degenerate name
        // order that cancels the heuristic signal, so it is skipped
        let passes: &[usize] = if state.model.is_some() { &[1, 2] } else { &[1] };
        for &score_idx in passes {
            // equal scores consume ranks in the same order the final sort uses,
            // so RRF monotonicity preserves the documented tie-breaks
            order.sort_by(|&a, &b| {
                let (x, y) = (&candidates[a], &candidates[b]);
                match score_idx {
                    1 => y.heur.partial_cmp(&x.heur),
                    _ => y.model.partial_cmp(&x.model),
                }.unwrap_or(cmp::Ordering::Equal)
                    .then(remainder_len(x.name, command)
                        .cmp(&remainder_len(y.name, command)))
                    .then(y.last_run.cmp(&x.last_run))
                    .then(x.name.cmp(y.name))
            });
            for (rank, &i) in order.iter().enumerate() {
                candidates[i].fused += 1.0 / (RRF_K + rank as f32);
            }
        }

        order.sort_by(|&a, &b| {
            let (x, y) = (&candidates[a], &candidates[b]);
            y.fused.partial_cmp(&x.fused).unwrap_or(cmp::Ordering::Equal)
                .then(remainder_len(x.name, command)
                    .cmp(&remainder_len(y.name, command)))
                .then(y.last_run.cmp(&x.last_run))
                .then(x.name.cmp(y.name))
        });
    }
    order.truncate(num);

    order.into_iter().map(|i| candidates[i].name).collect()
}

async fn handle(
    state: Arc<RwLock<State>>,
    last_save: Arc<AtomicI64>,
    training: Arc<AtomicBool>,
    mut stream: UnixStream,
    session: &mut Session,
    sendbuf: &mut Vec<u8>,
    recvbuf: &mut Vec<u8>,
) -> anyhow::Result<()> {
    loop {
        let msg = match recv_msg(&mut stream, recvbuf).await {
            Ok(msg) => msg,
            Err(ref err) if err.downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::UnexpectedEof)
                => break,
            Err(err) => return Err(err)
        };

        let now = msg.time.as_second();

        match msg.data {
            ClientMessageData::ChangeDir { cwd } => {
                session.cwd = cwd.to_vec();
            },
            ClientMessageData::ChangeEnv { key, value } => {
                match session.envs.binary_search_by_key(&&**key, |(k, _)| k.as_slice()) {
                    Ok(idx) => match value {
                        Some(value) => session.envs[idx].1 = (&**value).into(),
                        None => {
                            session.envs.remove(idx);
                        }
                    },
                    Err(idx) => if let Some(value) = value {
                        session.envs.insert(idx, ((&**key).into(), (&**value).into()));
                    }
                }
            },
            ClientMessageData::StartExecute { command, accepted } => {
                let command: Arc<str> = command.into();

                let start_offset = {
                    let mut state = state.write().await;

                    state.queue.touch(Arc::clone(&command));

                    state.store.append(&Record::Start(StartRecord {
                        session_id: session.session_id.to_string(),
                        time: msg.time,
                        cwd: session.cwd.clone().into(),
                        command: command.to_string(),
                        selected: accepted,
                    }))?
                };

                session.running.insert(msg.request_id, Running {
                    time: msg.time,
                    cwd: session.cwd.clone(),
                    command,
                    selected: accepted,
                    start_offset,
                });
            },
            ClientMessageData::EndExecute { request_id, code } => {
                if let Some(cmd) = session.running.remove(&request_id) {
                    let duration = (msg.time.as_duration() - cmd.time.as_duration())
                        .as_millis()
                        .max(0);
                    let duration: u64 = duration.try_into().unwrap_or_default();

                    let mut state = state.write().await;

                    state.store.append(&Record::End(EndRecord {
                        time: msg.time,
                        code,
                        duration,
                        start_offset: cmd.start_offset,
                    }))?;

                    state.index.observe(&Event {
                        time: msg.time,
                        cwd: cmd.cwd,
                        command: cmd.command,
                        code: Some(code),
                        selected: cmd.selected.is_some(),
                        session: Some(session.session_id.clone()),
                    });
                }
            },
            ClientMessageData::RequestSuggest { command } => {
                // serialize under the read lock into the connection's reused
                // buffer: no owned intermediates, and the lock is not held
                // across the socket write (one stalled client must not wedge
                // the whole daemon behind tokio lock fairness)
                let mut pushed = false;
                {
                    let state = state.read().await;
                    if let Some(command) = recommend(&state, session, command, 1).first().copied() {
                        serialize_msg(sendbuf, Some(msg.request_id),
                            ServerMessageData::PushSuggest { command })?;
                        pushed = true;
                    }
                }
                if pushed {
                    send_buf(&mut stream, sendbuf).await?;
                }
            },
            ClientMessageData::RequestHistory { command, num } => {
                {
                    let state = state.read().await;
                    let commands = recommend(&state, session, command, num.into());

                    info!(
                        session=?session.session_id,
                        request=?msg.request_id,
                        len=commands.len(),
                        "request history"
                    );

                    serialize_msg(sendbuf, Some(msg.request_id),
                        ServerMessageData::PushHistory { commands })?;
                }
                send_buf(&mut stream, sendbuf).await?;
            },
            ClientMessageData::RequestPrompt { .. } => (),
            ClientMessageData::RequestTrain => {
                // at most one training at a time: two concurrent runs would
                // race to swap the model and overwrite stats.bin
                if training.compare_exchange(false, true,
                    Ordering::AcqRel, Ordering::Acquire).is_err()
                {
                    info!("training already in progress; skipping");
                } else {
                info!("training triggered");

                let state = state.clone();
                let training = training.clone();
                tokio::spawn(async move {
                    // reset the flag even if this task panics
                    struct Guard(Arc<AtomicBool>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            self.0.store(false, Ordering::Release);
                        }
                    }
                    let _guard = Guard(training.clone());

                    let (history_dir, cache_dir) = {
                        let state = state.read().await;
                        (state.history_dir.clone(), state.cache_dir.clone())
                    };

                    match tokio::task::spawn_blocking(move || trainer::train(&history_dir, &cache_dir, Vec::new())).await {
                        Ok(Ok(Some((model, mut index)))) => {
                            let mut state = state.write().await;

                            // catch up records appended while the trainer
                            // ran: the trained table is a snapshot, and the
                            // observations made in the meantime live in the
                            // index being replaced
                            let resume = index.offsets.clone();
                            match store::scan(&state.history_dir, Some(&resume),
                                |event| index.observe(&event))
                            {
                                Ok(offsets) => {
                                    index.offsets = offsets;
                                    index.recompute_total_events();
                                },
                                Err(err) => warn!(?err, "training catch-up scan failed"),
                            }

                            state.model = Some(model);
                            state.index = index;

                            info!("training done");
                        },
                        Ok(Ok(None)) => {},
                        Ok(Err(err)) => warn!(?err, "training failed"),
                        Err(err) => warn!(?err, "training task panicked"),
                    }
                });
                }
            },
            ClientMessageData::ClientHello { .. } => anyhow::bail!("bad message")
        }

        // Daily save: at most once per 24h of message time. After the match so the
        // triggering observe is already in the snapshot; the offset is advanced to the
        // current log length so a restart's catch-up won't re-observe saved records.
        let last = last_save.load(Ordering::Acquire);
        if now - last > SAVE_INTERVAL_SECONDS
            && last_save.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire).is_ok()
        {
            let (mut index, cache_dir, (year, len)) = {
                let state = state.read().await;
                (state.index.clone(), state.cache_dir.clone(), state.store.position())
            };
            index.offsets.insert(year, len);
            tokio::task::spawn_blocking(move || {
                if let Err(err) = index.save(&cache_dir.join("stats.bin")) {
                    warn!(?err, "daily stats save failed");
                }
            });
        }
    }

    Ok(())
}

async fn recv_msg<'a>(stream: &mut UnixStream, buf: &'a mut Vec<u8>)
    -> anyhow::Result<ClientMessage<'a>>
{
    let mut lenbuf = [0; 4];

    stream.read_exact(&mut lenbuf).await?;
    buf.resize(u32::from_le_bytes(lenbuf) as usize, 0);
    stream.read_exact(buf).await?;

    Ok(cbor4ii::serde::from_slice(buf)?)
}

// Serialize into the connection's reused buffer. The caller writes it with
// send_buf once the borrow behind `data` is done, so the read lock never
// spans the socket write.
fn serialize_msg(
    buf: &mut Vec<u8>,
    request_id: Option<RequestId>,
    data: ServerMessageData<'_>
) -> anyhow::Result<()> {
    let msg = ServerMessage {
        request_id, data,
        time: jiff::Timestamp::now(),
    };

    buf.clear();
    cbor4ii::serde::to_writer(&mut *buf, &msg)?;

    Ok(())
}

async fn send_buf(stream: &mut UnixStream, buf: &mut [u8]) -> anyhow::Result<()> {
    let len: u32 = buf.len().try_into().unwrap();
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(buf).await?;

    Ok(())
}

async fn send_msg(
    stream: &mut UnixStream,
    buf: &mut Vec<u8>,
    request_id: Option<RequestId>,
    data: ServerMessageData<'_>
)
    -> anyhow::Result<()>
{
    serialize_msg(buf, request_id, data)?;
    send_buf(stream, buf).await
}

#[cfg(test)]
mod test {
    use super::*;

    fn event(command: &str, time_ms: i64, code: i32, cwd: &[u8]) -> Event {
        Event {
            time: Timestamp::from_millisecond(time_ms).unwrap(),
            cwd: cwd.to_vec(),
            command: command.into(),
            code: Some(code),
            selected: false,
            session: Some("s1".into()),
        }
    }

    fn state(events: &[(&str, i64, i32, &[u8])]) -> State {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-recommend");
        let history_dir = root.join("history");
        let cache_dir = root.join("cache");
        let store = HistoryStore::open(history_dir.clone()).unwrap();
        let mut index = Stats::default();
        for &(command, time_ms, code, cwd) in events {
            index.observe(&event(command, time_ms, code, cwd));
        }
        State {
            history_dir,
            cache_dir,
            store,
            queue: HistoryQueue::new(8),
            index,
            model: None,
        }
    }

    fn session(cwd: &[u8]) -> Session {
        Session {
            session_id: "s1".into(),
            cwd: cwd.to_vec(),
            envs: Vec::new(),
            running: HashMap::new(),
        }
    }

    #[test]
    fn empty_query_is_pure_recency_without_a_model() {
        let dir = b"/work/repo";
        let state = state(&[
            ("jj bookmark move master --to @-", 0, 0, dir),
            ("git status", 1000, 0, dir),
            ("jj bookmark move master --to @_", 2000, 1, dir),
        ]);
        // newest first regardless of the failure: the correction behaviour
        // belongs to the model, not to the no-model fallback
        let got = recommend(&state, &session(dir), "", 3);
        assert_eq!(got, vec![
            "jj bookmark move master --to @_",
            "git status",
            "jj bookmark move master --to @-",
        ]);
    }

    #[test]
    fn empty_query_follows_recency_when_the_latest_succeeded() {
        let dir = b"/work/repo";
        let state = state(&[
            ("jj bookmark move master --to @-", 0, 0, dir),
            ("git status", 1000, 0, dir),
        ]);
        let got = recommend(&state, &session(dir), "", 2);
        assert_eq!(got, vec!["git status", "jj bookmark move master --to @-"]);
    }

}
