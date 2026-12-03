//! WebSocket 연결 하나. 받은 메시지를 검증해 방의 채널로 넘기고, 방이 보낸 메시지를 내보냅니다.
//! 지연 주입은 이 층에서 합니다: 받은 메시지는 방에 넘기기 전에, 보낼 메시지는 소켓에 쓰기 전에 늦춥니다.

use crate::AppState;
use crate::lag::{LagSpec, delay_line};
use crate::room::{JoinReply, RoomHandle, RoomMsg, spawn_room};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use shared::config::NetSection;
use shared::protocol::{self, ClientMsg, PROTOCOL_VERSION, RejectReason, ServerMsg};
use shared::sim::PlayerId;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout};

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
                )
                .await;
                return;
            }
            let Some(room) = protocol::normalize_room_code(&room) else {
                reject(&mut sink, RejectReason::BadRoomCode).await;
                return;
            };
            let Some(name) = protocol::normalize_name(&name) else {
                reject(&mut sink, RejectReason::BadName).await;
                return;
            };
            (room, name)
        }
        _ => {
            reject(&mut sink, RejectReason::NotJoined).await;
            return;
        }
    };

    // 소켓이 막히면 지연선이 차고, 방의 try_send가 실패해서 방이 이 플레이어를 내보냅니다.
    let queue_max = net.send_queue_max as usize;
    let (out_tx, mut out_rx) = delay_line::<String>(lag, conn_id ^ 0x5eed_0001, queue_max);
    let write_timeout = Duration::from_secs_f64(net.write_timeout);
    let mut writer = tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            // 상대가 읽지 않아 송신 버퍼가 차면 send가 돌아오지 않으므로 시간 제한을 둡니다.
            match timeout(write_timeout, sink.send(Message::Text(m.into()))).await {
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
    let mut writer_done = false;
    let reason = loop {
        let frame = tokio::select! {
            f = next_frame(&mut stream) => f,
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
            rooms.get(code).cloned()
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
            continue;
        }
        match reply_rx.await {
            Ok(JoinReply::Accepted(id)) => return Ok((handle, id)),
            Ok(JoinReply::Full) => return Err(RejectReason::RoomFull),
            Ok(JoinReply::Closing) | Err(_) => continue,
        }
    }
    Err(RejectReason::ServerError)
}

/// 라운드 시드. 클라이언트가 맞힐 수 없어야 하므로(architecture.md 6절) 방 번호 같은 순번이 아니라
/// 표준 라이브러리의 `RandomState`가 실행마다 OS 난수로 정하는 키에서 얻습니다.
fn unpredictable_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(0x5eed);
    h.finish()
}

async fn reject(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    reason: RejectReason,
) {
    if let Ok(text) = protocol::encode(&ServerMsg::Rejected { reason }) {
        let _ = sink.send(Message::Text(text.into())).await;
    }
    let _ = sink.close().await;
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
