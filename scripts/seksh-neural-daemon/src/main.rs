use std::{ fs, io, env, cmp, collections::HashMap, sync::Arc, sync::atomic::{ AtomicI64, Ordering } };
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

use crate::nn::Network;
use crate::queue::HistoryQueue;
use crate::stats::{ Event, QueryContext, Stats, RECENT_LIMIT };
use crate::store::{ EndRecord, HistoryStore, Record, StartRecord };

mod linkedlist;
mod nn;
mod queue;
mod stats;
mod store;
mod trainer;

const DEFAULT_QUEUE_CAPACITY: usize = 4096;
const QUEUE_CAPACITY_ENV: &str = "SEK_NEURAL_QUEUE_CAPACITY";
const CANDIDATE_LIMIT: usize = 4096;
// how strongly recency outweighs the model score when the prefix is empty
const EMPTY_PREFIX_RECENCY: f32 = 1.5;
const STALE_FAILURE_SECONDS: f64 = 3600.0;
const FAILURE_PENALTY: f32 = 2.0;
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
        })
        .collect();

    info!(count, "importing entries");
    trainer::rebuild(&history_dir, &cache_dir, events)?;

    Ok(())
}

struct State {
    history_dir: PathBuf,
    cache_dir: PathBuf,
    store: HistoryStore,
    queue: HistoryQueue,
    index: Stats,
    model: Option<Network>,
}

async fn daemon(projdir: &ProjectDirs, path: &Path) -> anyhow::Result<()> {
    info!(?path, "listen neural daemon");

    let history_dir = projdir.data_local_dir().join("history");
    let cache_dir = projdir.cache_dir().join("history");
    fs::create_dir_all(&cache_dir)?;
    let store = HistoryStore::open(history_dir.clone())?;

    let index = Stats::open(&cache_dir, &history_dir)?;
    let model = Network::load(&cache_dir.join("model.bin")).ok();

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

    let listener = UnixListener::bind(path)
        .context("listen failed")?;

    loop {
        let accepted = listener.accept().await?;
        let (mut stream, _) = accepted;
        let state = state.clone();
        let last_save = last_save.clone();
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

// Rank candidates: expected score descending, then prefix quality
// (exact match first, then shorter remainder), then last run descending
fn recommend<'a>(state: &'a State, session: &Session, command: &'a str, num: usize) -> Vec<&'a str> {
    let Some(model) = state.model.as_ref().copied()
        .filter(|_| !command.trim().is_empty())
    else {
        return state.queue.prefix_matches(command, num);
    };

    let recent_commands: Vec<Arc<str>> = state.queue.recent(RECENT_LIMIT);
    let recent: Vec<&str> = recent_commands.iter().map(|command| &**command).collect();
    let ctx = QueryContext {
        now: Timestamp::now(),
        cwd: &session.cwd,
        recent: &recent,
    };

    let empty = command.is_empty();
    let mut scored: Vec<(f32, usize, Timestamp, &'a str)> = Vec::new();
    for (name, stats) in state.index.prefix(command, CANDIDATE_LIMIT) {
        let features = state.index.features(name, &ctx);
        let mut score = model.score(&features);
        if empty {
            // no prefix signal: lean on recency, the model still supplies context
            score += EMPTY_PREFIX_RECENCY * features.recency;
        }
        // an abandoned failure (latest run failed, not retried since) is stale noise
        if stats.last_failure == Some(stats.last_run)
            && (ctx.now - stats.last_run).as_millis_f64() > STALE_FAILURE_SECONDS * 1000.0
        {
            score -= FAILURE_PENALTY;
        }
        scored.push((
            score,
            name.len() - command.len(),
            stats.last_run,
            name,
        ));
    }

    if num == 0 {
        return Vec::new();
    }
    if num < scored.len() {
        scored.select_nth_unstable_by(num - 1, order);
        scored.truncate(num);
    }
    scored.sort_by(order);

    scored.into_iter().map(|(_, _, _, name)| name).collect()
}

fn order(a: &(f32, usize, Timestamp, &str), b: &(f32, usize, Timestamp, &str))
    -> cmp::Ordering
{
    b.0.partial_cmp(&a.0).unwrap_or(cmp::Ordering::Equal)
        .then(a.1.cmp(&b.1))
        .then(b.2.cmp(&a.2))
}

async fn handle(
    state: Arc<RwLock<State>>,
    last_save: Arc<AtomicI64>,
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
                    });
                }
            },
            ClientMessageData::RequestSuggest { command } => {
                let state = state.read().await;
                let commands = recommend(&state, session, command, 1);

                if let Some(command) = commands.first().copied() {
                    send_msg(
                        &mut stream,
                        sendbuf,
                        Some(msg.request_id),
                        ServerMessageData::PushSuggest { command }
                    ).await?;
                }
            },
            ClientMessageData::RequestHistory { command, num } => {
                let state = state.read().await;
                let commands = recommend(&state, session, command, num.into());

                info!(
                    session=?session.session_id,
                    request=?msg.request_id,
                    len=?commands.len(),
                    "request history"
                );

                send_msg(
                    &mut stream,
                    sendbuf,
                    Some(msg.request_id),
                    ServerMessageData::PushHistory { commands }
                ).await?;
            },
            ClientMessageData::RequestPrompt { .. } => (),
            ClientMessageData::RequestTrain => {
                info!("training triggered");

                let state = state.clone();
                tokio::spawn(async move {
                    let (history_dir, cache_dir) = {
                        let state = state.read().await;
                        (state.history_dir.clone(), state.cache_dir.clone())
                    };

                    match tokio::task::spawn_blocking(move || trainer::train(&history_dir, &cache_dir, Vec::new())).await {
                        Ok(Ok(Some((model, index)))) => {
                            let mut state = state.write().await;
                            state.model = Some(model);
                            state.index = index;

                            info!("training done");
                        },
                        Ok(Ok(None)) => {},
                        Ok(Err(err)) => warn!(?err, "training failed"),
                        Err(err) => warn!(?err, "training task panicked"),
                    }
                });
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

async fn send_msg(
    stream: &mut UnixStream,
    buf: &mut Vec<u8>,
    request_id: Option<RequestId>,
    data: ServerMessageData<'_>
)
    -> anyhow::Result<()>
{
    let msg = ServerMessage {
        request_id, data,
        time: jiff::Timestamp::now(),
    };

    buf.clear();
    cbor4ii::serde::to_writer(&mut *buf, &msg)?;
    drop(msg);

    let len: u32 = buf.len().try_into().unwrap();
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(buf).await?;

    Ok(())
}
