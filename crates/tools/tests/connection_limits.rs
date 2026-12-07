//! 연결에 거는 제한. 서버를 프로세스 안에 띄우고 실제 WebSocket으로 확인합니다.

// 시험의 준비 함수들입니다. `#[test]` 밖이라 clippy.toml의 시험 예외가 닿지 않지만, 준비가 실패하면 패닉으로
// 시험을 실패시키는 것이 맞습니다.
#![allow(clippy::unwrap_used)]

use futures_util::{SinkExt, StreamExt};
use server::lag::LagSpec;
use server::{ServerHandle, ServerOptions};
use shared::protocol::{self, ClientMsg, PROTOCOL_VERSION};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

const CONFIG: &str = "../../config/balance.toml";
/// 아래 두 시험은 실제 시간으로 잽니다. 서버 틱이나 읽기가 몇 초씩 밀려도 판정이 바뀌지 않게 여유를 크게 둡니다.
const IDLE_TIMEOUT: &str = "3.0";
const KEEPALIVE: &str = "0.5";
const CPU_NOTE: &str =
    " (WSL CPU 상한이 걸려 있으면 시간이 밀려 실패할 수 있습니다. `wsl-cap`으로 확인하세요)";
const MAP: &str = "../../maps/test.txt";

/// 임시 설정 파일. 시험이 실패해 도중에 끝나도 남지 않게 버려질 때 지웁니다.
struct TempConfig(PathBuf);

impl Drop for TempConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl std::ops::Deref for TempConfig {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

/// 저장소 설정에서 `[net]`의 줄 몇 개만 바꾼 설정 파일을 임시 디렉터리에 만듭니다.
fn config_with(name: &str, overrides: &[(&str, &str)]) -> TempConfig {
    let text = std::fs::read_to_string(CONFIG).unwrap();
    let mut changed = 0;
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            for (key, value) in overrides {
                if line.starts_with(&format!("{key} =")) {
                    changed += 1;
                    return format!("{key} = {value}");
                }
            }
            line.to_string()
        })
        .collect();
    assert_eq!(changed, overrides.len(), "바꿀 줄을 찾지 못함");
    let path =
        std::env::temp_dir().join(format!("undying-rite-{}-{name}.toml", std::process::id()));
    std::fs::write(&path, lines.join("\n")).unwrap();
    TempConfig(path)
}

async fn start(config: &Path) -> ServerHandle {
    server::set_quiet(true);
    server::start(ServerOptions {
        bind: ([127, 0, 0, 1], 0).into(),
        static_dir: None,
        config_path: config.into(),
        map_path: MAP.into(),
        default_lag: LagSpec::default(),
    })
    .await
    .unwrap()
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 입장하고 환영 메시지까지 받은 연결
async fn join(handle: &ServerHandle, room: &str) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", handle.addr))
        .await
        .unwrap();
    let join = protocol::encode(&ClientMsg::Join {
        protocol: PROTOCOL_VERSION,
        room: room.into(),
        name: "가".into(),
    })
    .unwrap();
    ws.send(Message::Text(join.into())).await.unwrap();
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) if t.contains(r#""type":"welcome""#) => return ws,
            Some(Ok(_)) => continue,
            other => panic!("환영 메시지 전에 끊김: {other:?}"),
        }
    }
}

async fn players_in(handle: &ServerHandle, room: &str) -> usize {
    handle
        .room_report(room)
        .await
        .map_or(0, |r| r.players.len())
}

#[tokio::test]
async fn pings_before_join_count_toward_the_message_limit() {
    let net = server::Setup::load(Path::new(CONFIG), Path::new(MAP))
        .unwrap()
        .cfg
        .net;
    let handle = start(Path::new(CONFIG)).await;
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", handle.addr))
        .await
        .unwrap();
    let (mut tx, mut rx) = ws.split();
    // 입장 메시지 없이 한꺼번에 받아 주는 수의 두 배를 보냅니다.
    for _ in 0..net.message_burst * 2 {
        if tx.send(Message::Ping(Vec::new().into())).await.is_err() {
            break;
        }
    }
    // 한도에 걸려 끊기면 바로 닫히고, 걸리지 않으면 입장 대기 시간이 다 지나서야 닫힙니다.
    let closed = tokio::time::timeout(Duration::from_secs_f64(net.join_timeout / 2.0), async {
        while let Some(m) = rx.next().await {
            if matches!(m, Ok(Message::Close(_)) | Err(_)) {
                return;
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "입장 전 Ping만 보내는 연결이 {}초 안에 끊기지 않음",
        net.join_timeout / 2.0
    );
}

/// FIN 없이 사라진 연결을 흉내 냅니다. 읽지도 보내지도 않으면 서버의 Ping에도 답하지 않습니다.
#[tokio::test]
async fn silent_connection_leaves_the_room_after_idle_timeout() {
    let config = config_with(
        "silent",
        &[
            ("idle_timeout", IDLE_TIMEOUT),
            ("keepalive_interval", KEEPALIVE),
        ],
    );
    let handle = start(&config).await;
    let ws = join(&handle, "SILENT").await;
    assert_eq!(players_in(&handle, "SILENT").await, 1);
    tokio::time::sleep(Duration::from_secs_f64(5.0)).await;
    assert_eq!(
        players_in(&handle, "SILENT").await,
        0,
        "아무것도 오지 않는 연결이 방에 남아 있음{CPU_NOTE}"
    );
    drop(ws);
}

/// 탭이 뒤로 간 브라우저처럼 읽기만 하고 아무것도 보내지 않는 연결. 서버의 Ping에 Pong으로 답하므로 남아야 합니다.
#[tokio::test]
async fn connection_that_only_answers_pings_stays() {
    let config = config_with(
        "reader",
        &[
            ("idle_timeout", IDLE_TIMEOUT),
            ("keepalive_interval", KEEPALIVE),
        ],
    );
    let handle = start(&config).await;
    let mut ws = join(&handle, "READER").await;
    let read = tokio::time::timeout(Duration::from_secs_f64(6.0), async {
        while let Some(m) = ws.next().await {
            if matches!(m, Ok(Message::Close(_)) | Err(_)) {
                return;
            }
        }
    })
    .await;
    assert!(read.is_err(), "읽기만 하는 연결이 끊김{CPU_NOTE}");
    assert_eq!(players_in(&handle, "READER").await, 1);
}
