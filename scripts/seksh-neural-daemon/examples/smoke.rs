use std::{ env, path::Path, process::Command, thread, time::Duration };
use jiff::{ Timestamp, SignedDuration };
use sek_protocol::{ AcceptSource, ClientMessage, ClientMessageData, ServerMessage, ServerMessageData };
use tokio::io::{ AsyncReadExt, AsyncWriteExt };
use tokio::net::UnixStream;
use tokio::runtime;

const SOCKET_ENV: &str = "SEK_IPC_PATH";

fn main() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = root.join("target");

    let socket = target.join("smoke.ipc");
    let data = target.join("smoke-data");
    let cache = target.join("smoke-cache");
    let run = target.join("smoke-runtime");

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&cache);
    let _ = std::fs::remove_dir_all(&run);
    std::fs::create_dir_all(&data)?;
    std::fs::create_dir_all(&cache)?;
    std::fs::create_dir_all(&run)?;

    let daemon_bin = std::env::current_exe()?.parent().unwrap()
        .join("../seksh-neural-daemon");
    let mut daemon = Command::new(daemon_bin)
        .env(SOCKET_ENV, &socket)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_CACHE_HOME", &cache)
        .env("XDG_RUNTIME_DIR", &run)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;

    let rt = runtime::Builder::new_current_thread().enable_io().build()?;
    rt.block_on(async {
        let mut stream = loop {
            match UnixStream::connect(&socket).await {
                Ok(stream) => break stream,
                Err(err) => {
                    if err.kind() != std::io::ErrorKind::NotFound &&
                        err.kind() != std::io::ErrorKind::ConnectionRefused {
                        return Err(anyhow::Error::from(err));
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        };

        let mut recvbuf = Vec::new();
        let mut sendbuf = Vec::new();

        // handshake
        send(&mut stream, &mut sendbuf, 1, ClientMessageData::ClientHello {
            version: "smoke",
            cwd: "/tmp".as_bytes().into(),
            envs: vec![],
        }).await?;
        let msg = recv(&mut stream, &mut recvbuf).await?;
        assert!(matches!(msg.data, ServerMessageData::ServerHello { .. }));

        // a command that failed long ago and was never retried gets pruned
        let stale = Timestamp::now() - SignedDuration::from_hours(24 * 120);
        send_at(&mut stream, &mut sendbuf, 2, stale, ClientMessageData::StartExecute {
            command: "git gone",
            accepted: None,
        }).await?;
        send_at(&mut stream, &mut sendbuf, 3, stale, ClientMessageData::EndExecute {
            request_id: std::num::NonZeroU64::new(2).unwrap(),
            code: 1,
        }).await?;

        // execute a few commands
        for (command, code) in [("git status", 0), ("git push", 0), ("ls", 0), ("git status", 1)] {
            send(&mut stream, &mut sendbuf, 2, ClientMessageData::StartExecute {
                command,
                accepted: None,
            }).await?;
            send(&mut stream, &mut sendbuf, 3, ClientMessageData::EndExecute {
                request_id: std::num::NonZeroU64::new(2).unwrap(),
                code,
            }).await?;
        }

        // accepted command: recorded as selected
        send(&mut stream, &mut sendbuf, 2, ClientMessageData::StartExecute {
            command: "git commit",
            accepted: Some(AcceptSource::Suggest),
        }).await?;
        send(&mut stream, &mut sendbuf, 3, ClientMessageData::EndExecute {
            request_id: std::num::NonZeroU64::new(2).unwrap(),
            code: 0,
        }).await?;

        // started but never finished: kept via the unpaired-Start path, neither
        // success nor failure, never pruned
        send(&mut stream, &mut sendbuf, 2, ClientMessageData::StartExecute {
            command: "git wip",
            accepted: None,
        }).await?;

        send(&mut stream, &mut sendbuf, 4, ClientMessageData::RequestHistory {
            command: "git",
            num: 10,
        }).await?;
        let msg = recv(&mut stream, &mut recvbuf).await?;
        if let ServerMessageData::PushHistory { commands } = msg.data {
            println!("before train: {commands:?}");
        }

        send(&mut stream, &mut sendbuf, 5, ClientMessageData::RequestSuggest {
            command: "git p",
        }).await?;
        let msg = recv(&mut stream, &mut recvbuf).await?;
        if let ServerMessageData::PushSuggest { command } = msg.data {
            println!("suggest: {command:?}");
        }

        // trigger training over ipc
        send(&mut stream, &mut sendbuf, 6, ClientMessageData::RequestTrain).await?;
        thread::sleep(Duration::from_millis(800));

        send(&mut stream, &mut sendbuf, 7, ClientMessageData::RequestHistory {
            command: "git",
            num: 10,
        }).await?;
        let msg = recv(&mut stream, &mut recvbuf).await?;
        if let ServerMessageData::PushHistory { commands } = msg.data {
            println!("after train: {commands:?}");
        }

        send(&mut stream, &mut sendbuf, 8, ClientMessageData::RequestHistory {
            command: "",
            num: 10,
        }).await?;
        let msg = recv(&mut stream, &mut recvbuf).await?;
        if let ServerMessageData::PushHistory { commands } = msg.data {
            println!("empty prefix: {commands:?}");
        }

        Ok(())
    })?;

    daemon.kill()?;
    daemon.wait()?;

    for (label, dir) in [("history", data.join("sek").join("history")),
        ("cache", cache.join("sek").join("history"))] {
        println!("{label} dir: {}", dir.display());
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            println!("  {}: size={}", path.file_name().unwrap().to_string_lossy(),
                path.metadata().map(|m| m.len()).unwrap_or(0));
        }
    }

    Ok(())
}

async fn send(
    stream: &mut UnixStream,
    buf: &mut Vec<u8>,
    request_id: u64,
    data: ClientMessageData<'_>,
) -> anyhow::Result<()> {
    send_at(stream, buf, request_id, Timestamp::now(), data).await
}

async fn send_at(
    stream: &mut UnixStream,
    buf: &mut Vec<u8>,
    request_id: u64,
    time: Timestamp,
    data: ClientMessageData<'_>,
) -> anyhow::Result<()> {
    let msg = ClientMessage {
        request_id: std::num::NonZeroU64::new(request_id).unwrap(),
        time,
        data,
    };

    buf.clear();
    cbor4ii::serde::to_writer(&mut *buf, &msg)?;

    let len: u32 = buf.len().try_into().unwrap();
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(buf).await?;
    stream.flush().await?;

    Ok(())
}

async fn recv<'a>(stream: &mut UnixStream, buf: &'a mut Vec<u8>) -> anyhow::Result<ServerMessage<'a>> {
    let mut lenbuf = [0; 4];
    stream.read_exact(&mut lenbuf).await?;
    buf.resize(u32::from_le_bytes(lenbuf) as usize, 0);
    stream.read_exact(buf).await?;
    Ok(cbor4ii::serde::from_slice(buf)?)
}

