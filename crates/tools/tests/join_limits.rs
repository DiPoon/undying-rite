//! 입장 전 연결에 거는 제한. 서버를 프로세스 안에 띄우고 실제 WebSocket으로 확인합니다.

use futures_util::{SinkExt, StreamExt};
use server::ServerOptions;
use server::lag::LagSpec;
use std::path::Path;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn pings_before_join_count_toward_the_message_limit() {
    let config = Path::new("../../config/balance.toml");
    let map = Path::new("../../maps/test.txt");
    let net = server::Setup::load(config, map).unwrap().cfg.net;
    server::set_quiet(true);
    let handle = server::start(ServerOptions {
        bind: ([127, 0, 0, 1], 0).into(),
        static_dir: None,
        config_path: config.into(),
        map_path: map.into(),
        default_lag: LagSpec::default(),
    })
    .await
    .unwrap();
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
