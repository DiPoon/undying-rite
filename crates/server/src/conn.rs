//! WebSocket 연결 하나. 받은 메시지를 검증해 방의 채널로 넘기고, 방이 보낸 메시지를 내보냅니다.
//! 지연 주입은 이 층에서 합니다: 받은 메시지는 방에 넘기기 전에, 보낼 메시지는 소켓에 쓰기 전에 늦춥니다.

use crate::AppState;
use crate::lag::{LagSpec, delay_line};
use crate::room::{JoinReply, RoomHandle, RoomMsg, Rooms, spawn_room};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{Sink, SinkExt, StreamExt};
use shared::config::NetSection;
use shared::protocol::{self, ClientMsg, PROTOCOL_VERSION, RejectReason, ServerMsg};
use shared::sim::PlayerId;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};

/// 방이 닫히는 중이라 새 방을 만들어 다시 들어가는 시도의 횟수
const JOIN_ATTEMPTS: usize = 3;

pub async fn handle(socket: WebSocket, app: AppState, lag: LagSpec, conn_id: u64) {
    let (mut sink, mut stream) = socket.split();
    let net = app.net().clone();
    let max_bytes = net.max_message_bytes as usize;

    // 입장 전에도 같은 한도로 셉니다. 그러지 않으면 입장 메시지 없이 Ping만 보내는 연결이 입장 대기 시간 내내
    // 제한 없이 프레임을 해석하게 하고 자동 Pong을 쓰게 합니다.
    let mut limit = MessageLimit::new(&net);
    let join_wait = Duration::from_secs_f64(net.join_timeout);
    let write_timeout = Duration::from_secs_f64(net.write_timeout);
    let first = match timeout(join_wait, next_text(&mut stream, &mut limit)).await {
        Ok(Some(t)) => t,
        _ => return,
    };
    let (room_code, name) = match protocol::decode_client(&first, max_bytes) {
        Ok(ClientMsg::Join {
            protocol: version,
            room,
            name,
        }) => {
            if version != PROTOCOL_VERSION {
                reject(
                    &mut sink,
                    RejectReason::ProtocolMismatch {
                        server: PROTOCOL_VERSION,
                    },
                    write_timeout,
                )
                .await;
                return;
            }
            let Some(room) = protocol::normalize_room_code(&room) else {
                reject(&mut sink, RejectReason::BadRoomCode, write_timeout).await;
                return;
            };
            let Some(name) = protocol::normalize_name(&name) else {
                reject(&mut sink, RejectReason::BadName, write_timeout).await;
                return;
            };
            (room, name)
        }
        _ => {
            reject(&mut sink, RejectReason::NotJoined, write_timeout).await;
            return;
        }
    };

    // 소켓이 막히면 지연선이 차고, 방의 try_send가 실패해서 방이 이 플레이어를 내보냅니다.
    let queue_max = net.send_queue_max as usize;
    let (out_tx, mut out_rx) = delay_line::<String>(lag, conn_id ^ 0x5eed_0001, queue_max);
    let keepalive_every = Duration::from_secs_f64(net.keepalive_interval);
    let mut writer = tokio::spawn(async move {
        // 받는 쪽 시간 제한(`idle_timeout`)으로 사라진 연결을 알아내려면 살아 있는 상대에게서는 무엇이든 와야 합니다.
        // 브라우저는 탭이 뒤로 가면 프레임 루프가 멈춰 입력도 지연 측정 메시지도 보내지 않지만, Ping에는 Pong으로 답합니다.
        let mut keepalive = interval_at(Instant::now() + keepalive_every, keepalive_every);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let msg = tokio::select! {
                m = out_rx.recv() => match m {
                    Some(m) => Message::Text(m.into()),
                    None => break,
                },
                _ = keepalive.tick() => Message::Ping(Default::default()),
            };
            // 상대가 읽지 않아 송신 버퍼가 차면 send가 돌아오지 않으므로 시간 제한을 둡니다.
            match timeout(write_timeout, sink.send(msg)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        let _ = timeout(write_timeout, sink.close()).await;
    });

    let (room, player) =
        match join_room(&app, &room_code, &name, out_tx.clone(), lag, conn_id).await {
            Ok(v) => v,
            Err(reason) => {
                crate::log!("[연결 {conn_id}] {name} → 방 {room_code} 입장 거절: {reason:?}");
                // 소켓은 writer가 가지고 있으므로 거절 메시지도 같은 길로 보냅니다.
                if let Ok(text) = protocol::encode(&ServerMsg::Rejected { reason }) {
                    let _ = out_tx.send(text).await;
                }
                drop(out_tx);
                let _ = writer.await;
                return;
            }
        };
    drop(out_tx);
    crate::log!(
        "[연결 {conn_id}] {name} → 방 {room_code} (지연 {}±{}ms)",
        lag.rtt_ms,
        lag.jitter_ms
    );

    let (delay_in_in, mut delay_in_rx) =
        delay_line::<RoomMsg>(lag, conn_id ^ 0x5eed_0002, queue_max);
    let room_tx = room.tx.clone();
    let forward = tokio::spawn(async move {
        while let Some(m) = delay_in_rx.recv().await {
            if room_tx.send(m).await.is_err() {
                return;
            }
        }
    });
    let idle_timeout = Duration::from_secs_f64(net.idle_timeout);
    let mut writer_done = false;
    let reason = loop {
        // FIN 없이 사라진 연결(와이파이 끊김, 절전)은 쓰기 쪽에서는 송신 버퍼가 다 찰 때까지 알 수 없어서,
        // 그동안 정원 한 자리를 차지합니다. 받는 쪽에 시간 제한을 둬서 빨리 내보냅니다.
        let frame = tokio::select! {
            f = timeout(idle_timeout, next_frame(&mut stream)) => match f {
                Ok(f) => f,
                Err(_) => break "받은 프레임 없음 (시간 초과)",
            },
            _ = &mut writer, if !writer_done => {
                writer_done = true;
                break "보내기 실패 또는 쓰기 시간 초과";
            }
        };
        let Some(frame) = frame else {
            break "연결 끊김";
        };
        if !limit.take() {
            break "초당 메시지 수 초과";
        }
        let Frame::Text(text) = frame else {
            continue;
        };
        let msg = match protocol::decode_client(&text, max_bytes) {
            Ok(m) => m,
            Err(_) => break "잘못된 메시지",
        };
        let room_msg = match msg {
            ClientMsg::Input { seq, input } => RoomMsg::Input { player, seq, input },
            ClientMsg::Ping { client_time } => RoomMsg::Ping {
                player,
                client_time,
            },
            ClientMsg::Join { .. } => continue,
        };
        if delay_in_in.send(room_msg).await.is_err() {
            break "방 닫힘";
        }
    };
    crate::log!("[연결 {conn_id}] {name} 종료: {reason}");
    drop(delay_in_in);
    let _ = forward.await;
    let _ = room.tx.send(RoomMsg::Leave { player }).await;
    if !writer_done {
        let _ = writer.await;
    }
}

async fn join_room(
    app: &AppState,
    code: &str,
    name: &str,
    out: mpsc::Sender<String>,
    lag: LagSpec,
    conn_id: u64,
) -> Result<(RoomHandle, PlayerId), RejectReason> {
    let rooms = app.rooms();
    for _ in 0..JOIN_ATTEMPTS {
        let existing = {
            let rooms = rooms.lock().unwrap_or_else(|e| e.into_inner());
            match rooms.get(code) {
                // 거절할 입장에 설정과 맵 파일을 읽지 않도록 먼저 확인합니다.
                None if rooms.len() >= app.net().max_rooms as usize => {
                    return Err(too_many_rooms(conn_id, code, rooms.len()));
                }
                h => h.cloned(),
            }
        };
        let handle = match existing {
            Some(h) => h,
            None => {
                // 방을 새로 만들 때마다 설정과 맵을 다시 읽어서, 고친 수치가 다음 방부터 적용되게 합니다.
                // 파일 읽기는 /mnt/e에서 수백 ms가 걸릴 수 있어 락 밖, 블로킹 전용 스레드에서 합니다.
                let loader = app.clone();
                let setup = match tokio::task::spawn_blocking(move || loader.load_setup()).await {
                    Ok(Ok(s)) => Arc::new(s),
                    Ok(Err(e)) => {
                        crate::log!("[연결 {conn_id}] 방을 만들지 못했습니다: {e}");
                        return Err(RejectReason::ServerError);
                    }
                    Err(e) => {
                        crate::log!("[연결 {conn_id}] 설정을 읽는 작업이 실패했습니다: {e}");
                        return Err(RejectReason::ServerError);
                    }
                };
                let mut rooms = rooms.lock().unwrap_or_else(|e| e.into_inner());
                // 읽는 사이에 다른 연결이 같은 방을 만들었으면 그 방에 들어갑니다.
                match rooms.get(code) {
                    Some(h) => h.clone(),
                    None => {
                        // 설정을 읽는 사이에 다른 연결들이 방을 만들었을 수 있습니다.
                        if rooms.len() >= app.net().max_rooms as usize {
                            return Err(too_many_rooms(conn_id, code, rooms.len()));
                        }
                        let id = app.next_id();
                        let idle_close = Duration::from_secs_f64(app.net().room_idle_close);
                        let seed = unpredictable_seed();
                        crate::log!("[방 {code}] 라운드 시드 {seed:016x} (재현용)");
                        let h =
                            spawn_room(code.to_string(), id, setup, seed, app.rooms(), idle_close);
                        rooms.insert(code.to_string(), h.clone());
                        h
                    }
                }
            }
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        let sent = handle
            .tx
            .send(RoomMsg::Join {
                name: name.to_string(),
                out: out.clone(),
                lag,
                reply: reply_tx,
            })
            .await;
        if sent.is_err() {
            forget_dead_room(&rooms, code, handle.id);
            continue;
        }
        match reply_rx.await {
            Ok(JoinReply::Accepted(id)) => return Ok((handle, id)),
            Ok(JoinReply::Full) => return Err(RejectReason::RoomFull),
            Ok(JoinReply::SendFailed | JoinReply::CannotPlace) => {
                return Err(RejectReason::ServerError);
            }
            // 닫히는 방은 `close()`에서 맵에서 스스로 빠지므로 다시 찾으면 새 방을 만듭니다.
            Ok(JoinReply::Closing) => continue,
            Err(_) => {
                forget_dead_room(&rooms, code, handle.id);
                continue;
            }
        }
    }
    crate::log!(
        "[연결 {conn_id}] 방 {code}: 입장을 {JOIN_ATTEMPTS}번 시도했지만 방이 닫히는 중이거나 응답하지 않아 모두 실패함"
    );
    Err(RejectReason::ServerError)
}

fn too_many_rooms(conn_id: u64, code: &str, rooms: usize) -> RejectReason {
    crate::log!("[연결 {conn_id}] 방 {code}를 만들지 않음: 이미 방이 {rooms}개 (net.max_rooms)");
    RejectReason::ServerError
}

/// 방 태스크가 `close()`를 거치지 않고 끝났으면(패닉 등) 맵에 죽은 핸들이 남아, 그대로 두면 서버를 다시 띄울
/// 때까지 그 방 코드로 들어갈 수 없습니다. 그사이 같은 코드로 새로 만든 방은 지우지 않도록 번호를 확인합니다.
fn forget_dead_room(rooms: &Rooms, code: &str, id: u64) {
    let mut rooms = rooms.lock().unwrap_or_else(|e| e.into_inner());
    if rooms.get(code).is_some_and(|h| h.id == id) {
        crate::log!("[방 {code}] 방 태스크가 응답하지 않아 목록에서 지움");
        rooms.remove(code);
    }
}

/// 라운드 시드. 클라이언트가 맞힐 수 없어야 하므로(architecture.md 6절) 방 번호 같은 순번이 아니라
/// 표준 라이브러리의 `RandomState`가 실행마다 OS 난수로 정하는 키에서 얻습니다.
fn unpredictable_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(0x5eed);
    h.finish()
}

/// 입장 전에 거절 이유를 보내고 닫습니다. 상대가 읽지 않아 송신 버퍼가 차 있으면 보내기도 닫기도 돌아오지 않으므로
/// 시간 제한을 둡니다. 그러지 않으면 읽지 않는 클라이언트가 이 태스크와 소켓을 끝없이 붙잡아 둘 수 있습니다.
async fn reject<S>(sink: &mut S, reason: RejectReason, write_timeout: Duration)
where
    S: Sink<Message> + Unpin,
{
    if let Ok(text) = protocol::encode(&ServerMsg::Rejected { reason })
        && timeout(write_timeout, sink.send(Message::Text(text.into())))
            .await
            .is_err()
    {
        return;
    }
    let _ = timeout(write_timeout, sink.close()).await;
}

/// 연결 하나의 메시지 수 제한 (토큰 버킷). 제어 프레임(Ping/Pong)도 서버가 받아 처리하는 것이므로 같이 셉니다.
/// 망이나 서버가 몇 초 멈췄다 풀리면 쌓여 있던 정상 메시지가 한꺼번에 읽히는데, 멈춘 시간만큼 토큰도 다시 차 있으므로
/// 끊기지 않습니다. 오래 보내는 양은 초당 한도를 넘지 못합니다.
struct MessageLimit {
    tokens: f64,
    burst: f64,
    per_sec: f64,
    last: Instant,
}

impl MessageLimit {
    fn new(net: &NetSection) -> Self {
        let burst = f64::from(net.message_burst);
        MessageLimit {
            tokens: burst,
            burst,
            per_sec: f64::from(net.max_messages_per_second),
            last: Instant::now(),
        }
    }

    /// 프레임 하나를 셉니다. 한도를 넘었으면 `false`.
    fn take(&mut self) -> bool {
        let now = Instant::now();
        self.tokens =
            (self.tokens + (now - self.last).as_secs_f64() * self.per_sec).min(self.burst);
        self.last = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

/// 다음 글자 메시지. 입장 메시지를 기다릴 때 쓰고, 건너뛰는 제어 프레임도 메시지 수 제한에 셉니다.
/// 연결이 끝나거나 한도를 넘으면 `None`.
async fn next_text(
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
    limit: &mut MessageLimit,
) -> Option<String> {
    loop {
        let frame = next_frame(stream).await?;
        if !limit.take() {
            return None;
        }
        match frame {
            Frame::Text(t) => return Some(t),
            Frame::Control => continue,
        }
    }
}

enum Frame {
    Text(String),
    /// Ping/Pong. 응답은 WebSocket 라이브러리가 합니다.
    Control,
}

/// 다음 프레임. 연결이 끝나면 `None`. 이진 메시지는 받지 않습니다.
async fn next_frame(stream: &mut futures_util::stream::SplitStream<WebSocket>) -> Option<Frame> {
    match stream.next().await? {
        Ok(Message::Text(t)) => Some(Frame::Text(t.as_str().to_owned())),
        Ok(Message::Ping(_) | Message::Pong(_)) => Some(Frame::Control),
        Ok(Message::Binary(_) | Message::Close(_)) | Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Inner, ServerOptions, Setup};
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;
    use std::task::{Context, Poll};

    fn app() -> AppState {
        app_with(|_| {})
    }

    fn app_with(change: impl FnOnce(&mut shared::config::NetSection)) -> AppState {
        let opts = ServerOptions {
            bind: ([127, 0, 0, 1], 0).into(),
            static_dir: None,
            config_path: "../../config/balance.toml".into(),
            map_path: "../../maps/test.txt".into(),
            default_lag: LagSpec::default(),
        };
        let setup = Setup::load(&opts.config_path, &opts.map_path).unwrap();
        let mut net = setup.cfg.net.clone();
        change(&mut net);
        AppState(Arc::new(Inner {
            rooms: Arc::new(Mutex::new(HashMap::new())),
            net,
            opts,
            next_id: AtomicU64::new(1),
        }))
    }

    /// 송신 버퍼가 찬 소켓처럼 영영 쓸 수 있게 되지 않는 쪽
    struct StuckSink;

    impl Sink<Message> for StuckSink {
        type Error = std::convert::Infallible;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }
        fn start_send(self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reject_gives_up_on_a_stuck_socket() {
        let mut sink = StuckSink;
        let done = timeout(
            Duration::from_secs(60),
            reject(&mut sink, RejectReason::NotJoined, Duration::from_secs(5)),
        )
        .await;
        assert!(done.is_ok(), "막힌 소켓에서 거절이 끝나지 않음");
    }

    #[tokio::test]
    async fn new_rooms_stop_at_max_rooms() {
        let app = app_with(|n| n.max_rooms = 1);
        let join = |code: &'static str| {
            let app = app.clone();
            async move {
                let (out_tx, out_rx) = mpsc::channel(4096);
                let r = join_room(&app, code, "가", out_tx, LagSpec::default(), 1).await;
                (r.map(|_| ()), out_rx)
            }
        };
        let (a, _keep_a) = join("A").await;
        assert_eq!(a, Ok(()));
        let (b, _) = join("B").await;
        assert_eq!(b, Err(RejectReason::ServerError), "방이 이미 1개");
        let (a2, _keep_a2) = join("A").await;
        assert_eq!(a2, Ok(()), "있는 방에는 들어감");
    }

    #[tokio::test]
    async fn dead_room_handle_is_replaced_by_a_new_room() {
        let app = app();
        let (dead_tx, dead_rx) = mpsc::channel(1);
        drop(dead_rx);
        app.rooms().lock().unwrap().insert(
            "DEAD".into(),
            RoomHandle {
                id: 999,
                tx: dead_tx,
            },
        );
        let (out_tx, _out_rx) = mpsc::channel(16);
        let (handle, _) = join_room(&app, "DEAD", "가", out_tx, LagSpec::default(), 1)
            .await
            .unwrap();
        assert_ne!(handle.id, 999);
        let current = app.rooms().lock().unwrap().get("DEAD").map(|h| h.id);
        assert_eq!(current, Some(handle.id));
    }
}
