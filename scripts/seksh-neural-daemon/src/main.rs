use std::{ io, env, cmp, sync::{ Arc, Mutex } };
use std::path::Path;
use anyhow::Context;
use tokio::runtime;
use tokio::io::{ AsyncReadExt, AsyncWriteExt };
use tokio::net::{ UnixListener, UnixStream };
use tracing::{ info, warn };
use directories::ProjectDirs;
use jiff::Timestamp;
use sek_protocol::{ FILENAME, RequestId, AcceptSource, ClientMessage, ServerMessage, ClientMessageData, ServerMessageData };

use crate::nn::Network;
use crate::queue::HistoryQueue;
use crate::stats::{ Event, QueryContext, Stats, RECENT_LIMIT };
use crate::store::{ EndRecord, Entry, HistoryStore, Record, StartRecord };

mod linkedlist;
mod nn;
mod queue;
mod stats;
mod store;
mod trainer;

const DEFAULT_QUEUE_CAPACITY: usize = 4096;
const QUEUE_CAPACITY_ENV: &str = "SEK_NEURAL_QUEUE_CAPACITY";
const CANDIDATE_LIMIT: usize = 4096;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let rt = runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;

    let projdir = ProjectDirs::from("", "", "sek")
        .context("Unable to retrieve project path from system")?;

    let path = if let Some(path) = env::var_os("SEK_IPC_PATH") {
        path.into()
    } else {
        projdir.runtime_dir()
            .unwrap_or_else(|| projdir.data_local_dir())
            .join(FILENAME)
    };

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }

    std::fs::remove_file(&path)
        .or_else(|err| if err.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err)
        })?;

    rt.block_on(daemon(&projdir, &path))
}

struct State {
    store: Mutex<HistoryStore>,
    queue: Mutex<HistoryQueue>,
    index: Mutex<Stats>,
    model: Mutex<Option<Network>>,
}

async fn daemon(projdir: &ProjectDirs, path: &Path) -> anyhow::Result<()> {
    info!(?path, "listen neural daemon");

    let history_dir = projdir.data_local_dir().join("history");
    let store = HistoryStore::open(history_dir.clone())?;

    let index = Stats::open(&history_dir)?;
    let model = Network::load(&history_dir.join("model.bin")).ok();

    let capacity = env::var(QUEUE_CAPACITY_ENV).ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_QUEUE_CAPACITY);

    let state = Arc::new(State {
        store: Mutex::new(store),
        queue: Mutex::new(HistoryQueue::new(capacity)),
        index: Mutex::new(index),
        model: Mutex::new(model),
    });

    let listener = UnixListener::bind(path)
        .context("listen failed")?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .context("listen sighup failed")?;

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut stream, _) = accepted?;
                let state = state.clone();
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
                        stream,
                        &mut session,
                        &mut sendbuf,
                        &mut recvbuf,
                    ).await {
                        warn!(session_id=session.session_id, ?err, "session is down");
                    }
                });
            }
            _ = sighup.recv() => {
                let state = state.clone();
                let history_dir = history_dir.clone();

                info!("training triggered");
                tokio::spawn(async move {
                    let train_dir = history_dir.clone();
                    match tokio::task::spawn_blocking(move || trainer::train(&train_dir)).await {
                        Ok(Ok(())) => {
                            let model = Network::load(&history_dir.join("model.bin")).ok();
                            let index = Stats::open(&history_dir).unwrap_or_default();

                            *state.model.lock().unwrap() = model;
                            *state.index.lock().unwrap() = index;

                            info!("training done");
                        }
                        Ok(Err(err)) => warn!(?err, "training failed"),
                        Err(err) => warn!(?err, "training task panicked"),
                    }
                });
            }
        }
    }
}

struct Session {
    session_id: String,
    cwd: String,
    envs: Vec<(Vec<u8>, Vec<u8>)>,
    recent: Vec<String>,
    running: Vec<Running>,
}

struct Running {
    request_id: RequestId,
    time: Timestamp,
    cwd: String,
    command: String,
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

        let session_id = format!(
            "{}-{}",
            ucred.pid().unwrap_or_default(),
            msg.time.as_millisecond(),
        );

        Ok(Session {
            session_id,
            cwd: String::from_utf8_lossy(cwd).into_owned(),
            envs: envs.into_iter()
                .map(|(k ,v)| ((&**k).into(), (&**v).into()))
                .collect(),
            recent: Vec::new(),
            running: Vec::new(),
        })
    }
}

// Rank candidates: expected score descending, then prefix quality
// (exact match first, then shorter remainder), then last run descending
fn recommend(state: &State, session: &Session, command: &str, num: usize) -> Vec<String> {
    let Some(model) = state.model.lock().unwrap().as_ref().copied() else {
        return state.queue.lock().unwrap()
            .prefix_matches(command, num)
            .into_iter()
            .map(|entry| entry.command)
            .collect();
    };

    let index = state.index.lock().unwrap();

    let recent: Vec<&str> = session.recent.iter().map(String::as_str).collect();
    let ctx = QueryContext {
        now: Timestamp::now(),
        cwd: &session.cwd,
        recent: &recent,
    };

    let mut scored: Vec<(f32, usize, Timestamp, String)> = Vec::new();
    for (name, stats) in index.prefix(command, CANDIDATE_LIMIT) {
        let features = index.features(name, &ctx);
        scored.push((
            model.score(&features),
            name.len() - command.len(),
            stats.last_run,
            name.to_string(),
        ));
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0).unwrap_or(cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
            .then(b.2.cmp(&a.2))
    });
    scored.truncate(num);

    scored.into_iter().map(|(_, _, _, command)| command).collect()
}

async fn handle(
    state: Arc<State>,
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

        match msg.data {
            ClientMessageData::ChangeDir { cwd } => {
                session.cwd = String::from_utf8_lossy(cwd).into_owned();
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
                session.recent.insert(0, command.into());
                session.recent.truncate(RECENT_LIMIT);

                let start_offset = state.store.lock().unwrap()
                    .append(&Record::Start(StartRecord {
                        session_id: session.session_id.clone(),
                        time: msg.time,
                        cwd: session.cwd.clone(),
                        command: command.into(),
                        selected: accepted,
                    }))?;

                session.running.push(Running {
                    request_id: msg.request_id,
                    time: msg.time,
                    cwd: session.cwd.clone(),
                    command: command.into(),
                    selected: accepted,
                    start_offset,
                });
                session.running.sort_by_key(|cmd| cmd.request_id);
            },
            ClientMessageData::EndExecute { request_id, code } => {
                if let Ok(idx) = session.running
                    .binary_search_by_key(&request_id, |cmd| cmd.request_id)
                {
                    let cmd = session.running.remove(idx);
                    let duration = (msg.time.as_duration() - cmd.time.as_duration())
                        .as_millis()
                        .max(0);
                    let duration: u64 = duration.try_into().unwrap_or_default();

                    state.store.lock().unwrap()
                        .append(&Record::End(EndRecord {
                            time: msg.time,
                            code,
                            duration,
                            start_offset: cmd.start_offset,
                        }))?;

                    state.queue.lock().unwrap()
                        .push(Entry {
                            time: msg.time,
                            code,
                            duration,
                            command: cmd.command.clone(),
                        });

                    state.index.lock().unwrap()
                        .observe(&Event {
                            session_id: session.session_id.clone(),
                            time: msg.time,
                            cwd: cmd.cwd,
                            command: cmd.command,
                            code,
                            selected: cmd.selected.is_some(),
                        });
                }
            },
            ClientMessageData::RequestSuggest { command } => {
                let commands = recommend(&state, session, command, 1);

                if let Some(command) = commands.first() {
                    send_msg(
                        &mut stream,
                        sendbuf,
                        Some(msg.request_id),
                        ServerMessageData::PushSuggest { command }
                    ).await?;
                }
            },
            ClientMessageData::RequestHistory { command, num } => {
                let commands = recommend(&state, session, command, num.into());

                info!(
                    session=?session.session_id,
                    request=?msg.request_id,
                    len=?commands.len(),
                    "request history"
                );

                let commands: Vec<&str> = commands.iter()
                    .map(String::as_str)
                    .collect();
                send_msg(
                    &mut stream,
                    sendbuf,
                    Some(msg.request_id),
                    ServerMessageData::PushHistory { commands }
                ).await?;
            },
            ClientMessageData::RequestPrompt { .. } => (),
            ClientMessageData::ClientHello { .. } => anyhow::bail!("bad message")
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
