//! 방 하나 = 태스크 하나. 라운드 상태를 혼자 소유하고 채널로만 바깥과 통신하므로 락이 없습니다.
//! M0에는 대기실이 없어서, 방이 만들어지면 바로 진행 상태로 틱을 돕니다.

use crate::Setup;
use crate::input_queue::{InputQueue, QueueParams, QueueStats};
use crate::lag::LagSpec;
use crate::stats::{Distribution, Samples};
use serde::Serialize;
use shared::SimParams;
use shared::protocol::{self, PROTOCOL_VERSION, RosterEntry, ServerMsg};
use shared::sim::{
    CharacterInput, PlayerId, PlayerInputs, RoundState, World, add_character, create_round,
    remove_character, step, step_character, view_for,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

pub type Rooms = Arc<Mutex<HashMap<String, RoomHandle>>>;

pub enum RoomMsg {
    Join {
        name: String,
        out: mpsc::Sender<String>,
        /// 이 연결에 넣는 지연. 환영 메시지로 클라이언트에 알려 줍니다.
        lag: LagSpec,
        reply: oneshot::Sender<JoinReply>,
    },
    Input {
        player: PlayerId,
        seq: u32,
        input: CharacterInput,
    },
    Ping {
        player: PlayerId,
        client_time: f64,
    },
    Leave {
        player: PlayerId,
    },
    Report {
        reply: oneshot::Sender<RoomReport>,
    },
}

#[derive(Debug)]
pub enum JoinReply {
    Accepted(PlayerId),
    Full,
    /// 방이 닫히는 중이라 새 방을 만들어 다시 들어가야 합니다
    Closing,
    /// 캐릭터를 놓지 못함(시작 지점 없음 등). 정원과 상관없는 서버 쪽 문제입니다
    CannotPlace,
    /// 환영 메시지를 보내지 못해 바로 내보냄. 그 연결의 송신 쪽이 이미 막히거나 닫힌 것이라 다시 시도하지 않습니다
    SendFailed,
}

#[derive(Clone)]
pub struct RoomHandle {
    pub id: u64,
    pub tx: mpsc::Sender<RoomMsg>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerReport {
    pub id: PlayerId,
    pub name: String,
    pub queue: QueueStats,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomReport {
    pub code: String,
    pub ticks: u64,
    /// 한 틱의 처리 시간 (입력 수집부터 전송까지)
    pub tick_duration: Distribution,
    /// 이어진 두 틱의 시작 시각 사이 간격
    pub tick_interval: Distribution,
    /// 밀려서 바로 이어서 처리한 틱 수
    pub catchup_ticks: u64,
    /// 너무 밀려서 건너뛴 틱 수
    pub skipped_ticks: u64,
    pub players: Vec<PlayerReport>,
}

struct Player {
    name: String,
    out: mpsc::Sender<String>,
    queue: InputQueue,
}

struct Room {
    code: String,
    id: u64,
    setup: Arc<Setup>,
    params: SimParams,
    queue_params: QueueParams,
    state: RoundState,
    players: BTreeMap<PlayerId, Player>,
    next_player: u32,
    had_players: bool,
    rooms: Rooms,
    last_tick_start: Option<Instant>,
    /// 틱 0의 시각. 틱 n은 이 시각에서 n틱 뒤에 돌도록 잡혀 있으므로, 여기서 지난 시간이 서버 시간축(`tick + skipped`)입니다.
    tick_base: Instant,
    durations: Samples,
    intervals: Samples,
    catchup_ticks: u64,
    skipped_ticks: u64,
}

/// 방 채널의 크기. 연결 태스크가 넣는 쪽이고, 차면 그 연결이 기다립니다.
const ROOM_CHANNEL: usize = 1024;

/// `idle_close`는 아무도 들어오지 않은 방을 닫기까지의 시간(`net.room_idle_close`)입니다. 다른 연결 제한값처럼
/// 방마다 다시 읽은 설정이 아니라 서버를 띄울 때의 값을 받습니다.
pub fn spawn_room(
    code: String,
    id: u64,
    setup: Arc<Setup>,
    seed: u64,
    rooms: Rooms,
    idle_close: Duration,
) -> RoomHandle {
    let (tx, rx) = mpsc::channel(ROOM_CHANNEL);
    let params = SimParams::from_config(&setup.cfg);
    let queue_params = QueueParams::from_config(&setup.cfg);
    let state = match create_round(&setup.cfg, &setup.map, seed, &[]) {
        Ok(s) => s,
        // 플레이어 없이 만드는 라운드는 실패할 수 없습니다.
        Err(_) => RoundState {
            tick: 0,
            rng: shared::rng::Rng::new(seed, 0),
            characters: Vec::new(),
        },
    };
    let room = Room {
        code,
        id,
        setup,
        params,
        queue_params,
        state,
        players: BTreeMap::new(),
        next_player: 1,
        had_players: false,
        rooms,
        last_tick_start: None,
        tick_base: Instant::now(),
        durations: Samples::default(),
        intervals: Samples::default(),
        catchup_ticks: 0,
        skipped_ticks: 0,
    };
    tokio::spawn(room.run(rx, idle_close));
    RoomHandle { id, tx }
}

impl Room {
    async fn run(mut self, mut rx: mpsc::Receiver<RoomMsg>, idle_limit: Duration) {
        let tick_rate = f64::from(self.params.tick_rate);
        let net = self.setup.cfg.net.clone();
        let offset = |n: u64| Duration::from_secs_f64(n as f64 / tick_rate);
        let created = Instant::now();
        self.tick_base = created;
        let base = created;
        let mut scheduled: u64 = 0;
        crate::log!("[방 {}] 열림", self.code);
        loop {
            let due = base + offset(scheduled + 1);
            tokio::select! {
                () = sleep_until(due) => {
                    let mut ran = 0;
                    loop {
                        let now = Instant::now();
                        if now < base + offset(scheduled + 1) {
                            break;
                        }
                        if ran >= net.max_catchup_ticks {
                            let behind = ((now - base).as_secs_f64() * tick_rate) as u64;
                            let skipped = behind.saturating_sub(scheduled);
                            self.skipped_ticks += skipped;
                            let qp = self.queue_params;
                            for p in self.players.values_mut() {
                                p.queue.skip_ticks(skipped, &qp);
                            }
                            // 기준 시각은 그대로 두고 건너뛴 틱까지 센 것으로 칩니다. 기준을 지금으로 다시 잡으면 마지막 틱 경계와
                            // 지금 사이의 몫(0~1틱)이 사라져 `tick + skipped`가 실제 시간보다 뒤처집니다.
                            scheduled = behind;
                            break;
                        }
                        // 밀린 틱을 연달아 돌리는 동안에도 이미 도착한 입력을 먼저 대기열에 넣습니다. 그러지 않으면
                        // 제때 온 입력이 있는데도 대기열이 비어 직전 입력을 대신 쓰고, 나중에 읽힌 입력은 늦었다고 버려집니다.
                        while let Ok(m) = rx.try_recv() {
                            self.handle(m);
                        }
                        // 이 틱에 이어 곧바로 돌릴 밀린 틱 수. 그 틱들의 입력도 방금 대기열에 들어갔습니다.
                        let due = ((now - base).as_secs_f64() * tick_rate) as u64;
                        let more = due.saturating_sub(scheduled + 1);
                        let backlog = more.min(u64::from(net.max_catchup_ticks - ran - 1));
                        self.tick(usize::try_from(backlog).unwrap_or(0));
                        scheduled += 1;
                        ran += 1;
                        if ran > 1 {
                            self.catchup_ticks += 1;
                        }
                    }
                }
                msg = rx.recv() => match msg {
                    Some(m) => self.handle(m),
                    None => return,
                },
            }
            let idle =
                self.players.is_empty() && (self.had_players || created.elapsed() > idle_limit);
            if idle {
                self.close(&mut rx);
                return;
            }
        }
    }

    fn handle(&mut self, msg: RoomMsg) {
        match msg {
            RoomMsg::Join {
                name,
                out,
                lag,
                reply,
            } => {
                let result = self.join(name, out, lag);
                let _ = reply.send(result);
            }
            RoomMsg::Input { player, seq, input } => {
                if let Some(p) = self.players.get_mut(&player) {
                    p.queue.push(seq, input, &self.queue_params);
                }
            }
            RoomMsg::Ping {
                player,
                client_time,
            } => {
                // 마지막으로 돈 틱에서 센 값이 아니라 기준 시각에서 센 값을 보냅니다. 방이 밀려 따라잡는 중에도
                // 실제 시간을 따라가는 서버 시간축이어야 클라이언트의 서버 시각 추정이 틀어지지 않습니다.
                let msg = ServerMsg::Pong {
                    client_time,
                    server_tick: self.tick_base.elapsed().as_secs_f64()
                        * f64::from(self.params.tick_rate),
                };
                self.send_or_drop(player, &msg);
            }
            RoomMsg::Leave { player } => self.leave(player, "연결 종료"),
            RoomMsg::Report { reply } => {
                let _ = reply.send(self.report());
            }
        }
    }

    fn join(&mut self, name: String, out: mpsc::Sender<String>, lag: LagSpec) -> JoinReply {
        if self.players.len() >= self.setup.cfg.room_capacity() {
            return JoinReply::Full;
        }
        let id = PlayerId(self.next_player);
        if let Err(e) = add_character(&mut self.state, &self.setup.cfg, &self.setup.map, id) {
            // 정원은 위에서 확인했으므로 여기서 실패하면 설정이나 맵의 문제입니다. "방이 꽉 찼습니다"로 가리지 않습니다.
            crate::log!("[방 {}] {name}을(를) 놓지 못했습니다: {e:?}", self.code);
            return JoinReply::CannotPlace;
        }
        self.next_player += 1;
        let welcome = ServerMsg::Welcome {
            protocol: PROTOCOL_VERSION,
            player_id: id,
            room: self.code.clone(),
            balance: self.setup.balance_text.clone(),
            map: self.setup.map_text.clone(),
            lag_ms: lag.rtt_ms,
            jitter_ms: lag.jitter_ms,
        };
        self.players.insert(
            id,
            Player {
                name: name.clone(),
                out,
                queue: InputQueue::default(),
            },
        );
        self.had_players = true;
        self.send_or_drop(id, &welcome);
        if !self.players.contains_key(&id) {
            return JoinReply::SendFailed;
        }
        crate::log!(
            "[방 {}] {name}({}) 입장, {}명",
            self.code,
            id.0,
            self.players.len()
        );
        self.broadcast_roster();
        // 명단을 보내다가 이 플레이어의 송신이 막혀 내보냈을 수도 있습니다.
        if !self.players.contains_key(&id) {
            return JoinReply::SendFailed;
        }
        JoinReply::Accepted(id)
    }

    fn leave(&mut self, id: PlayerId, why: &str) {
        if let Some(p) = self.players.remove(&id) {
            remove_character(&mut self.state, id);
            crate::log!(
                "[방 {}] {}({}) 퇴장: {why}, {}명",
                self.code,
                p.name,
                id.0,
                self.players.len()
            );
            self.broadcast_roster();
        }
    }

    fn broadcast_roster(&mut self) {
        let msg = ServerMsg::Roster {
            players: self
                .players
                .iter()
                .map(|(&id, p)| RosterEntry {
                    id,
                    name: p.name.clone(),
                })
                .collect(),
        };
        let failed: Vec<PlayerId> = self
            .players
            .keys()
            .copied()
            .filter(|&id| !self.try_send(id, &msg))
            .collect();
        // 보내기에 실패한 플레이어는 다 보낸 뒤에 내보냅니다. 루프 안에서 내보내면 그 퇴장이 보내는 새 명단 뒤에
        // 이 루프의 옛 명단이 남은 플레이어에게 다시 가서 명단이 거꾸로 돌아갑니다.
        self.drop_players(&failed);
    }

    /// 보냈으면 참. 연결이 닫혔거나 송신 대기열이 가득 차면 거짓입니다. 플레이어가 없으면 참으로 봅니다.
    fn try_send(&self, id: PlayerId, msg: &ServerMsg) -> bool {
        let Some(p) = self.players.get(&id) else {
            return true;
        };
        match protocol::encode(msg) {
            Ok(text) => p.out.try_send(text).is_ok(),
            Err(e) => {
                crate::log!("[방 {}] 메시지 인코딩 실패: {e}", self.code);
                true
            }
        }
    }

    fn send_or_drop(&mut self, id: PlayerId, msg: &ServerMsg) {
        if !self.try_send(id, msg) {
            self.drop_players(&[id]);
        }
    }

    fn drop_players(&mut self, ids: &[PlayerId]) {
        for &id in ids {
            self.leave(id, "보내기 실패 (연결 닫힘 또는 송신 대기열 가득 참)");
        }
    }

    /// `backlog`는 이 틱에 이어 곧바로 돌릴 밀린 틱 수입니다.
    fn tick(&mut self, backlog: usize) {
        let start = Instant::now();
        if let Some(prev) = self.last_tick_start {
            self.intervals.push((start - prev).as_micros() as u64);
        }
        self.last_tick_start = Some(start);

        let world = World {
            map: &self.setup.map,
        };
        let (state, params, qp) = (&self.state, &self.params, &self.queue_params);
        let frame: Vec<PlayerInputs> = self
            .players
            .iter_mut()
            .map(|(&id, p)| {
                let ch = state.characters.iter().find(|c| c.id == id);
                // 이 입력을 한 번 더 적용해도 캐릭터가 그대로인지. 버퍼를 늘리는 틱을 예측과 어긋나지 않게 넣는 데 씁니다.
                let is_noop = |input: &CharacterInput| {
                    ch.is_some_and(|c| {
                        let mut probe = c.clone();
                        step_character(&mut probe, input, &world, params);
                        probe == *c
                    })
                };
                PlayerInputs {
                    player: id,
                    inputs: p.queue.take_for_tick(qp, backlog, is_noop),
                }
            })
            .collect();
        let _events = step(&mut self.state, &world, &self.params, &frame);

        let mut failed = Vec::new();
        for (&id, p) in &self.players {
            let view = view_for(&self.state, id);
            let msg = ServerMsg::State {
                tick: view.tick,
                skipped: self.skipped_ticks,
                ack: p.queue.ack(),
                input_target: u32::try_from(p.queue.target(&self.queue_params)).unwrap_or(u32::MAX),
                me: view.me,
                others: view.others,
            };
            if !self.try_send(id, &msg) {
                failed.push(id);
            }
        }
        self.drop_players(&failed);
        self.durations.push(start.elapsed().as_micros() as u64);
    }

    fn report(&self) -> RoomReport {
        RoomReport {
            code: self.code.clone(),
            ticks: self.state.tick,
            tick_duration: self.durations.summary(),
            tick_interval: self.intervals.summary(),
            catchup_ticks: self.catchup_ticks,
            skipped_ticks: self.skipped_ticks,
            players: self
                .players
                .iter()
                .map(|(&id, p)| PlayerReport {
                    id,
                    name: p.name.clone(),
                    queue: p.queue.stats.clone(),
                })
                .collect(),
        }
    }

    fn close(&mut self, rx: &mut mpsc::Receiver<RoomMsg>) {
        {
            let mut rooms = self.rooms.lock().unwrap_or_else(|e| e.into_inner());
            if rooms.get(&self.code).is_some_and(|h| h.id == self.id) {
                rooms.remove(&self.code);
            }
        }
        rx.close();
        while let Ok(msg) = rx.try_recv() {
            match msg {
                RoomMsg::Join { reply, .. } => {
                    let _ = reply.send(JoinReply::Closing);
                }
                RoomMsg::Report { reply } => {
                    let _ = reply.send(self.report());
                }
                _ => {}
            }
        }
        crate::log!("[방 {}] 닫힘 ({}틱)", self.code, self.state.tick);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn moving() -> CharacterInput {
        CharacterInput {
            move_x: 1,
            move_y: 0,
            aim: 0.0,
        }
    }

    async fn report(h: &RoomHandle) -> RoomReport {
        let (tx, rx) = oneshot::channel();
        h.tx.send(RoomMsg::Report { reply: tx }).await.unwrap();
        rx.await.unwrap()
    }

    #[tokio::test]
    async fn join_fails_when_welcome_cannot_be_sent() {
        let setup = Arc::new(
            Setup::load(
                Path::new("../../config/balance.toml"),
                Path::new("../../maps/test.txt"),
            )
            .unwrap(),
        );
        let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
        let h = spawn_room("T".into(), 1, setup, 1, rooms, Duration::from_secs(60));
        let (out_tx, out_rx) = mpsc::channel(4);
        drop(out_rx);
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(RoomMsg::Join {
            name: "가".into(),
            out: out_tx,
            lag: LagSpec::default(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        assert!(matches!(reply_rx.await.unwrap(), JoinReply::SendFailed));
        // 방금 넣은 플레이어를 내보내 방이 비었으므로 방은 닫힙니다.
        let closed = tokio::time::timeout(Duration::from_secs(1), h.tx.closed()).await;
        assert!(closed.is_ok(), "빈 방이 닫히지 않음");
    }

    #[tokio::test]
    async fn join_fails_when_roster_cannot_be_sent() {
        let setup = Arc::new(
            Setup::load(
                Path::new("../../config/balance.toml"),
                Path::new("../../maps/test.txt"),
            )
            .unwrap(),
        );
        let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
        let h = spawn_room("T".into(), 1, setup, 1, rooms, Duration::from_secs(60));
        // 환영 메시지 한 개만 들어가고 명단은 들어가지 못하는 송신 쪽
        let (out_tx, _out_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(RoomMsg::Join {
            name: "가".into(),
            out: out_tx,
            lag: LagSpec::default(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        assert!(matches!(reply_rx.await.unwrap(), JoinReply::SendFailed));
    }

    #[tokio::test(start_paused = true)]
    async fn pong_reports_real_server_time_while_catching_up() {
        let setup = Arc::new(
            Setup::load(
                Path::new("../../config/balance.toml"),
                Path::new("../../maps/test.txt"),
            )
            .unwrap(),
        );
        assert_eq!(setup.cfg.sim.tick_rate, 30);
        let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
        let h = spawn_room("T".into(), 1, setup, 1, rooms, Duration::from_secs(60));
        let (out_tx, mut out_rx) = mpsc::channel(4096);
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(RoomMsg::Join {
            name: "가".into(),
            out: out_tx,
            lag: LagSpec::default(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        let JoinReply::Accepted(player) = reply_rx.await.unwrap() else {
            panic!("입장 실패");
        };
        // 방 태스크가 돌지 못하는 동안 지연 측정 메시지가 도착하고, 방은 5.5틱 늦게 깹니다.
        h.tx.try_send(RoomMsg::Ping {
            player,
            client_time: 1.0,
        })
        .unwrap();
        tokio::time::advance(Duration::from_secs_f64(5.5 / 30.0)).await;
        report(&h).await;
        let mut pong = None;
        while let Ok(m) = out_rx.try_recv() {
            if let Ok(ServerMsg::Pong { server_tick, .. }) = protocol::decode_server(&m) {
                pong = Some(server_tick);
            }
        }
        let t = pong.expect("지연 측정 응답이 없음");
        assert!((t - 5.5).abs() < 0.01, "응답한 서버 시각 {t}틱");
    }

    #[tokio::test(start_paused = true)]
    async fn skipping_ticks_keeps_the_tick_phase() {
        let setup = Arc::new(
            Setup::load(
                Path::new("../../config/balance.toml"),
                Path::new("../../maps/test.txt"),
            )
            .unwrap(),
        );
        assert_eq!(setup.cfg.sim.tick_rate, 30);
        assert_eq!(setup.cfg.net.max_catchup_ticks, 5);
        let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
        let h = spawn_room("T".into(), 1, setup, 1, rooms, Duration::from_secs(60));
        // 방 태스크가 시작해 기준 시각을 잡게 합니다.
        report(&h).await;
        let ticks = |n: f64| Duration::from_secs_f64(n / 30.0);
        // 시계를 옮긴 뒤 방 태스크가 타이머로 먼저 깨도록 몇 번 양보합니다. 바로 보고를 요청하면 방이 보고부터 처리할 수 있습니다.
        let settle = || async {
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
        };
        // 7.7틱 늦게 깨면 5틱을 돌리고 2틱을 건너뜁니다. 남은 0.7틱은 다음 틱까지의 몫으로 이어져야 합니다.
        tokio::time::advance(ticks(7.7)).await;
        settle().await;
        let r = report(&h).await;
        assert_eq!((r.ticks, r.skipped_ticks), (5, 2));
        tokio::time::advance(ticks(0.4)).await;
        settle().await;
        let r = report(&h).await;
        assert_eq!(
            r.ticks + r.skipped_ticks,
            8,
            "8틱째 경계가 지났는데 돌지 않음"
        );
    }

    /// 한 틱에 하나씩 보내는 플레이어의 방을, `gap`틱마다 `late`틱 늦게 깨웁니다. 늦은 동안의 입력은 제때 도착해 있습니다.
    async fn late_wakeups(late: u32, gap: u32, rounds: u32) -> QueueStats {
        let setup = Arc::new(
            Setup::load(
                Path::new("../../config/balance.toml"),
                Path::new("../../maps/test.txt"),
            )
            .unwrap(),
        );
        let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
        let h = spawn_room("T".into(), 1, setup, 1, rooms, Duration::from_secs(60));
        let (out_tx, _out_rx) = mpsc::channel(4096);
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(RoomMsg::Join {
            name: "가".into(),
            out: out_tx,
            lag: LagSpec::default(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        let JoinReply::Accepted(player) = reply_rx.await.unwrap() else {
            panic!("입장 실패");
        };
        let tick = Duration::from_secs_f64(1.0 / 30.0);
        let mut seq = 0;
        let send = |seq: u32| {
            h.tx.try_send(RoomMsg::Input {
                player,
                seq,
                input: moving(),
            })
            .unwrap();
        };
        // 한 틱에 하나씩 보내며 버퍼를 채운 상태로 만듭니다.
        for _ in 0..60 {
            seq += 1;
            send(seq);
            tokio::time::advance(tick).await;
        }
        for _ in 0..rounds {
            for _ in 0..late {
                seq += 1;
                send(seq);
            }
            tokio::time::advance(tick * late).await;
            for _ in 0..gap {
                seq += 1;
                send(seq);
                tokio::time::advance(tick).await;
            }
        }
        let r = report(&h).await;
        r.players[0].queue.clone()
    }

    #[tokio::test(start_paused = true)]
    async fn catch_up_ticks_use_inputs_that_already_arrived() {
        // 깨어날 때 타이머와 채널 중 어느 쪽이 먼저 처리될지는 실행마다 달라서, 여러 번 반복해야
        // 고치기 전 동작이 우연히 통과하지 않습니다(8번일 때 6번 중 1번 통과).
        let q = late_wakeups(5, 30, 40).await;
        assert_eq!((q.starved_ticks, q.late), (0, 0), "{q:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn late_wakeups_do_not_drain_the_buffer() {
        // 밀린 틱을 돌리기 전에 그 틱들의 입력까지 들어와 있다고 첫 틱이 하나 더 쓰면, 버퍼가 한 칸씩 얕아집니다.
        for late in [3, 4] {
            let q = late_wakeups(late, 150, 8).await;
            assert_eq!(
                (q.starved_ticks, q.late, q.catchup_ticks),
                (0, 0, 0),
                "{late}틱 늦음: {q:?}"
            );
        }
    }
}
