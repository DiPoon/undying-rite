//! 클라이언트 로직: 서버 메시지 해석, 자기 예측과 보정, 타인 보간, 서버 시각 추정, 화면에 그릴 상태.
//! 입출력이 없어서 브라우저(WebAssembly)와 화면 없는 테스트 클라이언트(네이티브)가 같은 코드를 돌립니다.
//! 시간은 호출하는 쪽이 `now_ms`(단조 증가하는 밀리초)로 넘깁니다.

pub mod clock;
pub mod interp;
pub mod predict;
pub mod render;

/// 네이티브와 WebAssembly의 결과를 비교하는 시나리오. `client-wasm`은 `client-core`에만 의존하므로 여기서 내보냅니다.
pub use shared::scenario;

use clock::{Playback, PlaybackParams, RateEstimator, RateParams, ServerClock};
use interp::Interpolator;
use predict::{PredictionStats, Predictor};
use render::{Camera, DebugInfo, MapRender, RenderCharacter, RenderState, Status};
use serde::Serialize;
use shared::math::Vec2;
use shared::protocol::{self, ClientMsg, PROTOCOL_VERSION, RejectReason, RosterEntry, ServerMsg};
use shared::sim::{CharacterInput, PlayerId, World};
use shared::{BalanceConfig, Map, SimParams};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const RECENT_ERROR_WINDOW_MS: f64 = 5000.0;
/// 보간용 상태 보관 개수에 더하는 여유 (초)
const SNAPSHOT_MARGIN_S: f64 = 1.0;

/// 재생 시각이 가장 새 상태보다 뒤에 있을 수 있는 최대 시간 (초). `PlaybackParams::max_behind_ticks`로 잘립니다.
fn max_playback_behind_s(cfg: &BalanceConfig) -> f64 {
    cfg.client.interp_delay + cfg.client.interp_arrival_window
}

/// 재생 시각이 가장 새 상태보다 `max_playback_behind_s`보다 더 뒤로 가지 않으므로 그만큼에 여유를 더해 보관합니다.
fn snapshot_capacity(cfg: &BalanceConfig) -> usize {
    let seconds = max_playback_behind_s(cfg) + SNAPSHOT_MARGIN_S;
    libm::ceil(seconds * f64::from(cfg.sim.tick_rate)) as usize
}
/// 밀린 틱을 한 번에 진행할 때 만들 입력. 앞의 `replay`개는 직전 입력, 뒤의 `fresh`개는 지금 키이고,
/// `discard`이면 남은 밀린 시간은 버립니다.
#[derive(Debug, PartialEq, Eq)]
struct CatchUp {
    replay: u32,
    fresh: u32,
    discard: bool,
}

/// `due`틱이 밀렸을 때 만들 입력을 정합니다. 서버는 대기열이 비면 다음 칸을 직전 입력으로 `max_substitute`칸까지
/// 채우고(이미 번호를 건너뛴 `skipped`칸 포함), 그보다 길면 멈춤 입력을 적용하며 버퍼(`buffer`칸)를 다시 채운 뒤
/// 그보다 앞쪽 입력은 버립니다.
/// - 직전 입력은 서버가 채웠거나 곧 채울 칸 수까지만 씁니다. 그보다 많이 쓰면 이미 뗀 키로 움직입니다.
/// - 서버가 다시 채우는 중이면 버퍼를 채울 만큼만 지금 키로 만들고 나머지 시간은 버립니다. 더 만들면 서버가 버릴 입력을
///   예측에 쓰게 됩니다.
/// - 짧게 밀렸을 때는 키가 마지막 틱에 바뀐 것으로 봅니다. 흔들림으로 서버가 대신 채운 칸과 맞추기 위해서입니다.
fn catch_up(due: u32, skipped: u32, buffer: u32, max_substitute: u32, max_ticks: u32) -> CatchUp {
    let buffer = buffer.max(1);
    let can_substitute = max_substitute.saturating_sub(skipped);
    let (replay, fresh, discard) = if due.saturating_sub(buffer) > can_substitute {
        (can_substitute, buffer, true)
    } else {
        let replay = due.saturating_sub(1).min(can_substitute);
        (replay, due - replay, false)
    };
    // 상한에 걸려도 지금 키는 적어도 한 틱 씁니다.
    let replay = replay.min(max_ticks.saturating_sub(1));
    let fresh = fresh.min(max_ticks - replay);
    CatchUp {
        replay,
        fresh,
        discard: discard || replay + fresh < due,
    }
}

/// 그릴 상태를 JSON으로 만들지 못했을 때의 마지막 대체값. `RenderState`의 모든 필드를 갖춥니다.
const FALLBACK_RENDER_JSON: &str = r#"{"status":"error","reject":null,"error":"render_json 실패","map_rev":0,"room":null,"camera":null,"characters":[],"debug":{"rtt_ms":null,"server_tick":null,"render_delay_ms":null,"pending_inputs":0,"seq":0,"ack":0,"last_error_cm":0.0,"recent_max_error_cm":0.0,"visual_offset_cm":0.0,"snaps":0,"interp_starved_pct":0.0,"recent_starved_pct":0.0,"arrival_spread_ms":0.0,"interp_margin_ms":null,"server_tick_rate":0.0,"injected_lag_ms":0,"injected_jitter_ms":0,"fps":0.0}}"#;
/// 최근 보간 멈춤 비율을 내는 이동 평균의 시간 상수
const RECENT_STARVED_MS: f64 = 5000.0;
/// 디버그 표시의 프레임 간격(FPS)을 내는 이동 평균의 계수
const FPS_SMOOTHING: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinError {
    BadRoomCode,
    BadName,
}

#[derive(Debug, Default, Clone, Copy)]
struct Controls {
    up: bool,
    down: bool,
    left: bool,
    right: bool,
    pointer_px: Option<(f64, f64)>,
}

struct Session {
    player_id: PlayerId,
    room: String,
    cfg: BalanceConfig,
    params: SimParams,
    map: Map,
    tick_ms: f64,
    predictor: Predictor,
    remote: Interpolator,
    playback: Playback,
    clock: ServerClock,
    /// 방에 있는 플레이어와, 나갔지만 아직 그려지고 있는 플레이어의 이름
    roster: BTreeMap<PlayerId, String>,
    last_ping_ms: Option<f64>,
    /// 다음 로컬 틱까지 쌓인 시간 (틱 단위, 0~1)
    accum_ticks: f64,
    rate: RateEstimator,
    last_state_tick: Option<u64>,
    last_ack: u32,
    last_input: CharacterInput,
    /// 마지막으로 그린 화면의 카메라와 그 화면에 그린 자기 위치. 사용자는 이 화면을 보고 포인터를 놓았습니다.
    drawn: Option<(Camera, Vec2)>,
    /// 서버가 이 플레이어의 입력을 모아 두려는 칸 수 (상태 메시지로 받음)
    input_target: u32,
    recent_errors: VecDeque<(f64, f64)>,
    last_server_pos: Option<Vec2>,
    server_distance_m: f64,
    last_render_ms: Option<f64>,
    recent_starved: f64,
    states_received: u64,
    /// 서버가 이 연결에 넣는 지연 (왕복 ms, 흔들림 ± ms)
    injected_lag: (u32, u32),
}

/// 도구가 예측 품질을 숫자로 확인할 때 쓰는 요약
#[derive(Debug, Clone, Serialize, Default)]
pub struct ClientReport {
    pub prediction: PredictionStats,
    pub interp_frames: u64,
    pub interp_starved_frames: u64,
    pub states_received: u64,
    pub decode_errors: u64,
    pub rtt_ms: Option<f64>,
    /// 서버가 확정한 자기 캐릭터 위치를 이어 붙인 이동 거리
    pub server_distance_m: f64,
}

pub struct Client {
    status: Status,
    reject: Option<RejectReason>,
    error: Option<String>,
    session: Option<Session>,
    controls: Controls,
    viewport: (f64, f64),
    outbox: Vec<String>,
    last_now: Option<f64>,
    frame_ms: Option<f64>,
    map_rev: u32,
    decode_errors: u64,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    pub fn new() -> Self {
        Client {
            status: Status::Connecting,
            reject: None,
            error: None,
            session: None,
            controls: Controls::default(),
            viewport: (0.0, 0.0),
            outbox: Vec::new(),
            last_now: None,
            frame_ms: None,
            map_rev: 0,
            decode_errors: 0,
        }
    }

    /// 입장 메시지를 만듭니다. 방 코드와 이름이 규칙에 맞지 않으면 오류를 돌려줍니다.
    pub fn join_message(&mut self, room: &str, name: &str) -> Result<String, JoinError> {
        let room = protocol::normalize_room_code(room).ok_or(JoinError::BadRoomCode)?;
        let name = protocol::normalize_name(name).ok_or(JoinError::BadName)?;
        protocol::encode(&ClientMsg::Join {
            protocol: PROTOCOL_VERSION,
            room,
            name,
        })
        .map_err(|_| JoinError::BadName)
    }

    pub fn set_viewport(&mut self, width_px: f64, height_px: f64) {
        self.viewport = (width_px, height_px);
    }

    pub fn set_keys(&mut self, up: bool, down: bool, left: bool, right: bool) {
        self.controls.up = up;
        self.controls.down = down;
        self.controls.left = left;
        self.controls.right = right;
    }

    pub fn set_pointer(&mut self, x_px: f64, y_px: f64) {
        if x_px.is_finite() && y_px.is_finite() {
            self.controls.pointer_px = Some((x_px, y_px));
        }
    }

    /// 서버가 보낸 메시지 하나를 처리합니다. 해석하지 못한 메시지는 세고 버립니다.
    pub fn on_message(&mut self, text: &str, now_ms: f64) -> Result<(), String> {
        // 유한하지 않은 시각이 세션에 들어가면 도착 기록과 재생 시각이 NaN에 머물러 되돌아오지 않습니다.
        if !now_ms.is_finite() {
            return Err(format!("시각 값이 유한하지 않습니다: {now_ms}"));
        }
        let msg = match protocol::decode_server(text) {
            Ok(m) => m,
            Err(e) => {
                self.decode_errors += 1;
                return Err(e.to_string());
            }
        };
        match msg {
            ServerMsg::Welcome {
                protocol: version,
                player_id,
                room,
                balance,
                map,
                lag_ms,
                jitter_ms,
            } => {
                let r = self.on_welcome(version, player_id, room, &balance, &map);
                if let Some(s) = self.session.as_mut() {
                    s.injected_lag = (lag_ms, jitter_ms);
                }
                r
            }
            ServerMsg::Rejected { reason } => {
                self.status = Status::Rejected;
                self.reject = Some(reason);
                self.session = None;
                Ok(())
            }
            ServerMsg::Roster { players } => {
                if let Some(s) = self.session.as_mut() {
                    s.set_roster(players);
                }
                Ok(())
            }
            ServerMsg::State {
                tick,
                skipped,
                ack,
                input_target,
                me,
                others,
            } => {
                if let Some(s) = self.session.as_mut() {
                    s.on_state(tick, skipped, ack, me.as_ref(), others, now_ms);
                    s.input_target = input_target;
                }
                Ok(())
            }
            ServerMsg::Pong {
                client_time,
                server_tick,
            } => {
                if let Some(s) = self.session.as_mut() {
                    let rate = s.ticks_per_ms();
                    s.clock.on_pong(client_time, server_tick, now_ms, rate);
                }
                Ok(())
            }
        }
    }

    fn on_welcome(
        &mut self,
        version: u32,
        player_id: PlayerId,
        room: String,
        balance: &str,
        map_text: &str,
    ) -> Result<(), String> {
        if version != PROTOCOL_VERSION {
            self.status = Status::Rejected;
            self.reject = Some(RejectReason::ProtocolMismatch { server: version });
            return Err(format!(
                "프로토콜 버전이 다릅니다 (서버 {version}, 클라이언트 {PROTOCOL_VERSION})"
            ));
        }
        let setup = BalanceConfig::from_toml_str(balance)
            .map_err(|e| e.to_string())
            .and_then(|cfg| {
                Map::parse(map_text, &cfg)
                    .map(|m| (cfg, m))
                    .map_err(|e| e.to_string())
            });
        let (cfg, map) = match setup {
            Ok(v) => v,
            Err(e) => {
                self.status = Status::Error;
                self.error = Some(e.clone());
                return Err(e);
            }
        };
        let params = SimParams::from_config(&cfg);
        let input_target = cfg.net.input_buffer_target;
        let cl = &cfg.client;
        let playback = Playback::new(PlaybackParams {
            arrival_window_ms: cl.interp_arrival_window * 1000.0,
            rate_adjust: cl.interp_rate_adjust,
            starved_slowdown: cl.interp_starved_slowdown,
            snap_ticks: params.seconds_to_ticks(cl.interp_snap),
            max_behind_ticks: params.seconds_to_ticks(max_playback_behind_s(&cfg)),
        });
        let rate = RateEstimator::new(RateParams {
            window_ms: cl.rate_window * 1000.0,
            min_span_ms: cl.rate_min_span * 1000.0,
            max_deviation: cl.rate_max_deviation,
        });
        let snapshots = snapshot_capacity(&cfg);
        self.session = Some(Session {
            player_id,
            room,
            tick_ms: params.tick_ms(),
            cfg,
            params,
            map,
            predictor: Predictor::default(),
            remote: Interpolator::new(snapshots),
            playback,
            clock: ServerClock::default(),
            roster: BTreeMap::new(),
            last_ping_ms: None,
            accum_ticks: 0.0,
            rate,
            last_state_tick: None,
            last_ack: 0,
            last_input: CharacterInput::default(),
            drawn: None,
            input_target,
            recent_errors: VecDeque::new(),
            last_server_pos: None,
            server_distance_m: 0.0,
            last_render_ms: None,
            recent_starved: 0.0,
            injected_lag: (0, 0),
            states_received: 0,
        });
        self.status = Status::Joined;
        self.map_rev += 1;
        Ok(())
    }

    /// 시간을 진행합니다. 로컬 틱마다 입력을 만들어 예측하고, 보낼 메시지를 돌려줍니다.
    pub fn update(&mut self, now_ms: f64) -> Vec<String> {
        // 유한하지 않은 시각은 이 프레임을 건너뜁니다. 보낼 메시지는 다음 정상 호출 때 나갑니다.
        if !now_ms.is_finite() {
            return Vec::new();
        }
        let dt = match self.last_now {
            Some(last) => (now_ms - last).max(0.0),
            None => 0.0,
        };
        self.last_now = Some(now_ms);
        if dt > 0.0 {
            self.frame_ms = Some(match self.frame_ms {
                None => dt,
                Some(f) => f + (dt - f) * FPS_SMOOTHING,
            });
        }
        let controls = self.controls;
        let viewport = self.viewport;
        // 끊긴 뒤에도 예측을 돌리면 서버가 모르는 이동을 화면에 계속 그리게 됩니다.
        let joined = self.is_joined();
        if let Some(s) = self.session.as_mut().filter(|_| joined) {
            s.update(now_ms, dt, controls, viewport, &mut self.outbox);
        }
        std::mem::take(&mut self.outbox)
    }

    /// 서버와의 연결이 끊겼을 때 부릅니다. 그 뒤로는 예측을 멈추고 보낼 메시지도 만들지 않습니다.
    /// 거절이나 오류로 이미 끝난 상태는 그 이유를 보여 줘야 하므로 그대로 둡니다.
    pub fn on_disconnect(&mut self) {
        if matches!(self.status, Status::Connecting | Status::Joined) {
            self.status = Status::Disconnected;
        }
    }

    pub fn render_state(&mut self) -> RenderState {
        let viewport = self.viewport;
        let fps = self
            .frame_ms
            .map_or(0.0, |f| if f > 0.0 { 1000.0 / f } else { 0.0 });
        let mut rs = RenderState {
            status: self.status.clone(),
            reject: self.reject.clone(),
            error: self.error.clone(),
            map_rev: self.map_rev,
            room: None,
            camera: None,
            characters: Vec::new(),
            debug: DebugInfo {
                fps,
                ..DebugInfo::default()
            },
        };
        if let Some(s) = self.session.as_mut() {
            s.fill_render(&mut rs, viewport, self.last_now.unwrap_or(0.0));
        }
        rs
    }

    pub fn render_json(&mut self) -> String {
        let rs = self.render_state();
        protocol::encode(&rs).unwrap_or_else(|e| {
            // 그리는 쪽이 모든 필드를 읽으므로, 실패해도 같은 모양의 올바른 JSON을 돌려줍니다.
            let fallback = RenderState {
                status: Status::Error,
                reject: None,
                error: Some(format!("그릴 상태를 만들지 못했습니다: {e}")),
                map_rev: self.map_rev,
                room: None,
                camera: None,
                characters: Vec::new(),
                debug: DebugInfo::default(),
            };
            protocol::encode(&fallback).unwrap_or_else(|_| FALLBACK_RENDER_JSON.to_string())
        })
    }

    pub fn map_render(&self) -> Option<MapRender> {
        self.session.as_ref().map(|s| MapRender {
            width: s.map.width(),
            height: s.map.height(),
            rows: s
                .map
                .tiles()
                .chunks(s.map.width().max(1) as usize)
                .map(<[shared::Tile]>::to_vec)
                .collect(),
        })
    }

    pub fn map_json(&self) -> String {
        self.map_render()
            .and_then(|m| protocol::encode(&m).ok())
            .unwrap_or_else(|| "null".into())
    }

    pub fn report(&self) -> ClientReport {
        match &self.session {
            None => ClientReport {
                decode_errors: self.decode_errors,
                ..ClientReport::default()
            },
            Some(s) => ClientReport {
                prediction: s.predictor.stats.clone(),
                interp_frames: s.remote.frames,
                interp_starved_frames: s.remote.starved_frames,
                states_received: s.states_received,
                decode_errors: self.decode_errors,
                rtt_ms: s.clock.rtt_ms(),
                server_distance_m: s.server_distance_m,
            },
        }
    }

    pub fn player_id(&self) -> Option<PlayerId> {
        self.session.as_ref().map(|s| s.player_id)
    }

    pub fn is_joined(&self) -> bool {
        matches!(self.status, Status::Joined)
    }
}

impl Session {
    fn set_roster(&mut self, players: Vec<RosterEntry>) {
        let present: BTreeSet<PlayerId> = players.iter().map(|p| p.id).collect();
        // 나간 플레이어도 보간 지연만큼 과거의 상태로 잠깐 더 그려지므로, 그때까지 이름을 남깁니다.
        // 번호는 방 안에서 다시 쓰이지 않아 섞이지 않습니다.
        let remote = &self.remote;
        self.roster
            .retain(|id, _| present.contains(id) || remote.holds(*id));
        self.roster
            .extend(players.into_iter().map(|p| (p.id, p.name)));
    }

    fn on_state(
        &mut self,
        tick: u64,
        skipped: u64,
        ack: u32,
        me: Option<&shared::Character>,
        others: Vec<shared::OtherCharacter>,
        now_ms: f64,
    ) {
        if self.last_state_tick.is_some_and(|t| t >= tick) {
            return;
        }
        self.last_state_tick = Some(tick);
        self.last_ack = ack;
        self.states_received += 1;
        if let Some(m) = me {
            if let Some(prev) = self.last_server_pos {
                self.server_distance_m += prev.distance(m.pos);
            }
            self.last_server_pos = Some(m.pos);
        }
        let world = World { map: &self.map };
        if let Some(c) = self.predictor.on_server_state(
            ack,
            me,
            &world,
            &self.params,
            self.cfg.client.correction_snap,
        ) {
            self.recent_errors.push_back((now_ms, c.error_m));
        }
        while self
            .recent_errors
            .front()
            .is_some_and(|&(t, _)| now_ms - t > RECENT_ERROR_WINDOW_MS)
        {
            self.recent_errors.pop_front();
        }
        // 서버 속도 추정, 보간 재생, 스냅숏은 서버 시간축(틱 + 건너뛴 틱)으로 다룹니다. 서버가 틱을 건너뛰어도
        // 계단이 생기지 않아, 서버가 이미 따라잡은 밀림을 클라이언트가 입력을 덜 만들어 한 번 더 보정하지 않습니다.
        let timeline = tick.saturating_add(skipped);
        self.remote.push(timeline, others);
        self.playback.on_state(timeline, now_ms);
        self.rate.push(now_ms, timeline);
    }

    fn update(
        &mut self,
        now_ms: f64,
        dt: f64,
        controls: Controls,
        viewport: (f64, f64),
        outbox: &mut Vec<String>,
    ) {
        let ping_ms = self.cfg.client.ping_interval * 1000.0;
        if self.last_ping_ms.is_none_or(|t| now_ms - t >= ping_ms) {
            self.last_ping_ms = Some(now_ms);
            if let Ok(m) = protocol::encode(&ClientMsg::Ping {
                client_time: now_ms,
            }) {
                outbox.push(m);
            }
        }

        // 멈춘 동안 서버가 직전 입력으로 채운 칸은 그 시간을 이미 쓴 것입니다. 그 시간분 입력을 새 번호로 또 만들면
        // 서버 대기열이 그만큼 길어진 채 남아, 이 플레이어가 다른 사람 화면에 한동안 늦게 보입니다.
        let skipped = self.predictor.take_skipped_slots();
        // 프레임 사이가 너무 길면(탭이 숨겨졌다 돌아온 경우 등) 그 사이의 시간은 예측에 쓰지 않고 버립니다.
        if self.predictor.is_active() && dt <= self.cfg.client.max_frame_gap * 1000.0 {
            // 명목 틱레이트가 아니라 서버 틱이 이 시계로 실제로 가는 속도로 진행합니다.
            self.accum_ticks += dt * self.ticks_per_ms();
            self.accum_ticks = (self.accum_ticks - f64::from(skipped)).max(0.0);
            let due = libm::floor(self.accum_ticks) as u32;
            let plan = catch_up(
                due,
                skipped,
                self.input_target,
                self.cfg.net.input_max_substitute,
                self.cfg.client.max_catchup_ticks,
            );
            let now_input = self.input_from(controls, viewport);
            for i in 0..plan.replay + plan.fresh {
                let input = if i < plan.replay {
                    self.last_input
                } else {
                    now_input
                };
                self.last_input = input;
                let world = World { map: &self.map };
                let max_pending = self.cfg.client.max_pending_inputs as usize;
                if let Some(seq) =
                    self.predictor
                        .local_tick(input, &world, &self.params, max_pending)
                    && let Ok(m) = protocol::encode(&ClientMsg::Input { seq, input })
                {
                    outbox.push(m);
                }
            }
            self.accum_ticks = if plan.discard {
                0.0
            } else {
                self.accum_ticks - f64::from(due)
            };
        } else {
            // 이 멈춤 동안 서버는 멈춤 입력으로 버퍼를 다시 채우므로, 멈추기 전 키를 이어 쓰면 이미 뗀 키로 움직이게 됩니다.
            self.accum_ticks = 0.0;
            self.last_input = self.input_from(controls, viewport);
        }

        self.predictor
            .decay(dt, self.cfg.client.correction_smoothing * 1000.0);
        let delay_ticks = self.params.seconds_to_ticks(self.cfg.client.interp_delay);
        let newest = self.remote.newest_tick();
        self.playback
            .advance(now_ms, dt, self.ticks_per_ms(), delay_ticks, newest);
    }

    fn ticks_per_ms(&self) -> f64 {
        self.rate.ticks_per_ms(1.0 / self.tick_ms)
    }

    fn camera(&self, viewport: (f64, f64), center: Vec2) -> Option<Camera> {
        let cam = &self.cfg.camera;
        Camera::compute(
            viewport.0,
            viewport.1,
            center,
            cam.view_height,
            cam.max_aspect_w / cam.max_aspect_h,
        )
    }

    fn input_from(&self, c: Controls, viewport: (f64, f64)) -> CharacterInput {
        let move_x = i8::from(c.right) - i8::from(c.left);
        let move_y = i8::from(c.down) - i8::from(c.up);
        let pose = self.predictor.render_pose(self.accum_ticks);
        // 포인터는 마지막으로 그린 화면 위의 위치이므로, 그 화면의 카메라와 그 화면에 그린 자기 위치로 방향을 구합니다.
        // 아직 그린 적이 없으면(화면 없는 클라이언트) 지금 예측 위치로 셉니다.
        let view = self.drawn.or_else(|| {
            let (pos, _) = pose?;
            Some((self.camera(viewport, pos)?, pos))
        });
        let aim = match (pose, view, c.pointer_px) {
            (Some((_, facing)), Some((cam, pos)), Some((px, py))) => {
                let d = cam.screen_to_world(px, py) - pos;
                if d == Vec2::ZERO {
                    facing
                } else {
                    libm::atan2(d.y, d.x)
                }
            }
            (Some((_, facing)), _, _) => facing,
            (None, _, _) => 0.0,
        };
        CharacterInput {
            move_x,
            move_y,
            aim,
        }
    }

    fn fill_render(&mut self, rs: &mut RenderState, viewport: (f64, f64), now_ms: f64) {
        let alpha = self.accum_ticks;
        let me = self.predictor.render_pose(alpha);
        let center = me.map_or(
            Vec2::new(
                f64::from(self.map.width()) * 0.5,
                f64::from(self.map.height()) * 0.5,
            ),
            |(p, _)| p,
        );
        let camera = self.camera(viewport, center);
        self.drawn = camera.zip(me.map(|(pos, _)| pos));
        let radius = self.params.radius;
        let name_of = |id: PlayerId, roster: &BTreeMap<PlayerId, String>| {
            roster.get(&id).cloned().unwrap_or_default()
        };
        // 이름표 위치와, 그 위치가 세계를 보여 주는 사각형 안에 있는지. 몸은 그 사각형으로 잘리지만 이름표는
        // 화면 전체를 덮는 글자 층이라, 밖에 있는 것을 숨기지 않으면 가린 영역의 상대 위치가 드러납니다.
        let label = |p: Vec2| match camera {
            Some(c) => {
                let (x, y) = c.world_to_screen(Vec2::new(p.x, p.y - radius));
                let inside = x >= c.view_x
                    && x <= c.view_x + c.view_w
                    && y >= c.view_y
                    && y <= c.view_y + c.view_h;
                (x, y, inside)
            }
            None => (0.0, 0.0, false),
        };
        let starved_before = self.remote.starved_frames;
        let others = match self.playback.tick() {
            Some(t) => self.remote.sample(t),
            None => Vec::new(),
        };
        let starved = if self.remote.starved_frames > starved_before {
            1.0
        } else {
            0.0
        };
        let dt = self.last_render_ms.map_or(0.0, |t| (now_ms - t).max(0.0));
        self.last_render_ms = Some(now_ms);
        self.recent_starved +=
            (starved - self.recent_starved) * (1.0 - libm::exp(-dt / RECENT_STARVED_MS));
        for o in others {
            let (lx, ly, lv) = label(o.pos);
            rs.characters.push(RenderCharacter {
                id: o.id,
                name: name_of(o.id, &self.roster),
                is_self: false,
                x: o.pos.x,
                y: o.pos.y,
                facing: o.facing,
                radius,
                label_x: lx,
                label_y: ly,
                label_visible: lv,
            });
        }
        if let Some((pos, facing)) = me {
            let (lx, ly, lv) = label(pos);
            rs.characters.push(RenderCharacter {
                id: self.player_id,
                name: name_of(self.player_id, &self.roster),
                is_self: true,
                x: pos.x,
                y: pos.y,
                facing,
                radius,
                label_x: lx,
                label_y: ly,
                label_visible: lv,
            });
        }
        rs.room = Some(self.room.clone());
        rs.camera = camera;
        let server_tick = self.clock.server_tick(now_ms, self.ticks_per_ms());
        let stats = &self.predictor.stats;
        rs.debug.rtt_ms = self.clock.rtt_ms();
        rs.debug.server_tick = server_tick;
        rs.debug.render_delay_ms = match (server_tick, self.playback.tick()) {
            (Some(s), Some(p)) => Some((s - p) / self.ticks_per_ms()),
            _ => None,
        };
        rs.debug.pending_inputs = self.predictor.pending_len();
        rs.debug.seq = self.predictor.last_seq();
        rs.debug.ack = self.last_ack;
        rs.debug.last_error_cm = stats.last_error_m * 100.0;
        rs.debug.recent_max_error_cm = self
            .recent_errors
            .iter()
            .map(|&(_, e)| e)
            .fold(0.0, f64::max)
            * 100.0;
        rs.debug.visual_offset_cm = self.predictor.visual_offset().length() * 100.0;
        rs.debug.snaps = stats.snaps;
        rs.debug.recent_starved_pct = self.recent_starved * 100.0;
        (rs.debug.injected_lag_ms, rs.debug.injected_jitter_ms) = self.injected_lag;
        rs.debug.interp_margin_ms = match (self.remote.newest_tick(), self.playback.tick()) {
            (Some(n), Some(p)) => Some((n as f64 - p) / self.ticks_per_ms()),
            _ => None,
        };
        rs.debug.arrival_spread_ms =
            self.playback.arrival_spread_ticks(self.ticks_per_ms()) / self.ticks_per_ms();
        rs.debug.server_tick_rate = self.ticks_per_ms() * 1000.0;
        rs.debug.interp_starved_pct = if self.remote.frames == 0 {
            0.0
        } else {
            self.remote.starved_frames as f64 * 100.0 / self.remote.frames as f64
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_finite_time_never_reaches_the_session() {
        let balance = include_str!("../../../config/balance.toml");
        let map = include_str!("../../../maps/test.txt");
        let welcome = protocol::encode(&ServerMsg::Welcome {
            protocol: PROTOCOL_VERSION,
            player_id: PlayerId(1),
            room: "T".into(),
            balance: balance.into(),
            map: map.into(),
            lag_ms: 0,
            jitter_ms: 0,
        })
        .unwrap();
        let mut c = Client::new();
        c.on_message(&welcome, 0.0).unwrap();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(c.update(bad).is_empty());
            assert!(c.on_message(&welcome, bad).is_err());
        }
        // 정상 시각으로 돌아오면 핑이 나가고, 그 핑의 시각은 유한합니다.
        let out = c.update(10.0);
        assert!(
            out.iter()
                .any(|m| m.contains(r#""type":"ping","client_time":10.0"#)),
            "{out:?}"
        );
    }

    fn state_with_me(tick: u64, ack: u32) -> String {
        state_with_target(tick, ack, 3)
    }

    fn state_with_target(tick: u64, ack: u32, input_target: u32) -> String {
        protocol::encode(&ServerMsg::State {
            tick,
            skipped: 0,
            ack,
            input_target,
            me: Some(shared::sim::Character {
                id: PlayerId(1),
                pos: Vec2::new(1.5, 1.5),
                vel: Vec2::new(0.0, 0.0),
                facing: 0.0,
            }),
            others: vec![],
        })
        .unwrap()
    }

    fn joined_client() -> Client {
        let welcome = protocol::encode(&ServerMsg::Welcome {
            protocol: PROTOCOL_VERSION,
            player_id: PlayerId(1),
            room: "T".into(),
            balance: include_str!("../../../config/balance.toml").into(),
            map: include_str!("../../../maps/test.txt").into(),
            lag_ms: 0,
            jitter_ms: 0,
        })
        .unwrap();
        let mut c = Client::new();
        c.set_viewport(1280.0, 720.0);
        c.on_message(&welcome, 0.0).unwrap();
        c.on_message(&state_with_me(0, 0), 0.0).unwrap();
        c
    }

    #[test]
    fn slots_the_server_filled_are_not_sent_again() {
        let inputs = |out: Vec<String>| {
            out.iter()
                .filter(|m| m.contains(r#""type":"input""#))
                .count()
        };
        let mut c = joined_client();
        c.set_keys(false, false, false, true);
        let mut now = 0.0;
        let mut sent = 0;
        for _ in 0..30 {
            now += 1000.0 / 30.0;
            sent += inputs(c.update(now));
        }
        // 210ms(6.3틱) 멈춘 동안 서버는 버퍼를 다 쓰고 3칸을 직전 입력으로 채웠고, 그 상태가 다음 프레임보다 먼저 처리됩니다.
        c.on_message(&state_with_me(30, sent as u32 + 3), now + 200.0)
            .unwrap();
        now += 210.0;
        // 남은 시간은 3.3틱에 지난 프레임의 자투리(1틱 미만)를 더한 만큼입니다. 고치기 전에는 6~7개를 보냈습니다.
        let n = inputs(c.update(now));
        assert!((3..=4).contains(&n), "보낸 입력 {n}개");
    }

    #[test]
    fn catch_up_replays_only_what_the_server_can_fill() {
        let plan = |due, skipped| catch_up(due, skipped, 3, 4, 8);
        let c = |replay, fresh, discard| CatchUp {
            replay,
            fresh,
            discard,
        };
        assert_eq!(plan(0, 0), c(0, 0, false));
        assert_eq!(plan(1, 0), c(0, 1, false));
        assert_eq!(
            plan(3, 0),
            c(2, 1, false),
            "짧게 밀리면 마지막 틱만 지금 키"
        );
        assert_eq!(
            plan(7, 0),
            c(4, 3, false),
            "버퍼 3 + 대신 채우기 4까지는 버리지 않음"
        );
        assert_eq!(plan(18, 0), c(4, 3, true), "서버가 다시 채우는 중");
        assert_eq!(plan(14, 4), c(0, 3, true), "이미 4칸을 건너뜀");
        assert_eq!(
            catch_up(7, 0, 3, 4, 5),
            c(4, 1, true),
            "한 번에 만드는 수의 상한"
        );
        assert_eq!(
            catch_up(2, 0, 3, 4, 1),
            c(0, 1, true),
            "상한 1이어도 지금 키"
        );
        assert_eq!(
            catch_up(12, 0, 3, 8, 8),
            c(7, 1, true),
            "대신 쓰기가 많아도 지금 키 한 틱"
        );
        assert_eq!(
            catch_up(9, 0, 7, 4, 16),
            c(4, 5, false),
            "서버가 버퍼를 늘려 둔 경우"
        );
        assert_eq!(
            catch_up(2, 0, 0, 4, 8),
            c(1, 1, false),
            "버퍼 0이어도 지금 키 한 틱"
        );
    }

    /// 보낸 입력들의 `move_x` (이 시험들은 오른쪽과 멈춤만 씁니다)
    fn move_x_of(out: &[String]) -> Vec<i8> {
        out.iter()
            .filter(|m| m.contains(r#""type":"input""#))
            .map(|m| i8::from(m.contains(r#""move_x":1"#)))
            .collect()
    }

    #[test]
    fn keys_released_during_a_long_pause_are_not_replayed() {
        let mut c = joined_client();
        c.set_keys(false, false, false, true);
        let mut now = 0.0;
        for _ in 0..30 {
            now += 1000.0 / 30.0;
            c.update(now);
        }
        c.set_keys(false, false, false, false);
        // max_frame_gap(1초)를 넘는 멈춤이라 이 프레임은 입력을 만들지 않습니다.
        now += 2000.0;
        assert!(move_x_of(&c.update(now)).is_empty());
        // 그 다음 프레임도 조금 늦어 밀린 틱을 만들 때, 멈추기 전의 오른쪽 키를 되풀이하면 안 됩니다.
        now += 110.0;
        let sent = move_x_of(&c.update(now));
        assert!(!sent.is_empty() && sent.iter().all(|&x| x == 0), "{sent:?}");
    }

    /// 오른쪽을 누른 채 달리다가 `gap_ms` 동안 프레임이 멈추고, 그사이 키를 뗍니다(탭을 숨기면 브라우저가 키를 모두 뗌).
    /// 돌아와 처음 보내는 입력들의 `move_x`를 돌려줍니다.
    fn inputs_after_gap(gap_ms: f64, state_first_ack: Option<u32>) -> Vec<i8> {
        let mut c = joined_client();
        c.set_keys(false, false, false, true);
        let mut now = 0.0;
        let mut sent = 0;
        for _ in 0..30 {
            now += 1000.0 / 30.0;
            sent += c
                .update(now)
                .iter()
                .filter(|m| m.contains(r#""type":"input""#))
                .count();
        }
        c.set_keys(false, false, false, false);
        if let Some(extra) = state_first_ack {
            c.on_message(&state_with_me(30, sent as u32 + extra), now + gap_ms - 10.0)
                .unwrap();
        }
        now += gap_ms;
        move_x_of(&c.update(now))
    }

    #[test]
    fn a_leaving_player_keeps_the_name_while_still_drawn() {
        let mut c = joined_client();
        let roster = |ids: &[(u32, &str)]| {
            protocol::encode(&ServerMsg::Roster {
                players: ids
                    .iter()
                    .map(|&(id, name)| RosterEntry {
                        id: PlayerId(id),
                        name: name.into(),
                    })
                    .collect(),
            })
            .unwrap()
        };
        let state = |tick: u64, with_other: bool| {
            let others = if with_other {
                vec![shared::OtherCharacter {
                    id: PlayerId(2),
                    pos: Vec2::new(3.5, 1.5),
                    facing: 0.0,
                }]
            } else {
                vec![]
            };
            match protocol::decode_server(&state_with_target(tick, 0, 3)).unwrap() {
                ServerMsg::State {
                    tick,
                    skipped,
                    ack,
                    input_target,
                    me,
                    ..
                } => protocol::encode(&ServerMsg::State {
                    tick,
                    skipped,
                    ack,
                    input_target,
                    me,
                    others,
                })
                .unwrap(),
                _ => unreachable!(),
            }
        };
        let tick_ms = 1000.0 / 30.0;
        c.on_message(&roster(&[(1, "가"), (2, "나")]), 0.0).unwrap();
        // 10틱까지 있던 상대가 나갑니다. 명단은 바로 바뀌지만 보간 지연 때문에 상대는 잠깐 더 그려집니다.
        for tick in 1..=12u64 {
            let now = tick as f64 * tick_ms;
            c.on_message(&state(tick, tick <= 10), now).unwrap();
            if tick == 11 {
                c.on_message(&roster(&[(1, "가")]), now).unwrap();
            }
            c.update(now);
        }
        let rs = c.render_state();
        let other = rs.characters.iter().find(|ch| !ch.is_self);
        assert_eq!(other.map(|ch| ch.name.as_str()), Some("나"));
    }

    #[test]
    fn catch_up_uses_the_buffer_the_server_reports() {
        // 310ms(9~10틱) 멈춤. 서버가 버퍼를 3칸으로 두면 다시 채우는 중이라 4 + 3개만 만들고, 7칸으로 늘려 두었으면
        // 아직 다시 채우는 중이 아니라 밀린 만큼 모두 만듭니다.
        let sent_after_gap = |target: u32| {
            let mut c = joined_client();
            c.on_message(&state_with_target(1, 0, target), 0.0).unwrap();
            c.set_keys(false, false, false, true);
            let mut now = 0.0;
            for _ in 0..30 {
                now += 1000.0 / 30.0;
                c.update(now);
            }
            now += 310.0;
            move_x_of(&c.update(now)).len()
        };
        assert_eq!(sent_after_gap(3), 7);
        let n = sent_after_gap(7);
        assert!((9..=10).contains(&n), "보낸 입력 {n}개");
    }

    #[test]
    fn long_gap_does_not_replay_released_keys() {
        // 600ms(18틱): 서버는 버퍼 3칸과 직전 입력 4칸을 쓰고 멈춤 입력으로 다시 채우는 중입니다.
        // 숨겨진 동안 받은 상태로 4칸을 건너뛰었으면 버퍼를 채울 3개만 지금 키(뗌)로 만듭니다.
        assert_eq!(inputs_after_gap(600.0, Some(4)), vec![0, 0, 0]);
        // 상태보다 프레임이 먼저면 서버가 직전 입력으로 채운 4칸은 같은 입력으로, 그 뒤 3개는 지금 키로 만듭니다.
        assert_eq!(inputs_after_gap(600.0, None), vec![1, 1, 1, 1, 0, 0, 0]);
    }

    #[test]
    fn prediction_stops_after_disconnect() {
        let welcome = protocol::encode(&ServerMsg::Welcome {
            protocol: PROTOCOL_VERSION,
            player_id: PlayerId(1),
            room: "T".into(),
            balance: include_str!("../../../config/balance.toml").into(),
            map: include_str!("../../../maps/test.txt").into(),
            lag_ms: 0,
            jitter_ms: 0,
        })
        .unwrap();
        let state = protocol::encode(&ServerMsg::State {
            tick: 0,
            skipped: 0,
            ack: 0,
            input_target: 3,
            me: Some(shared::sim::Character {
                id: PlayerId(1),
                pos: Vec2::new(1.5, 1.5),
                vel: Vec2::new(0.0, 0.0),
                facing: 0.0,
            }),
            others: vec![],
        })
        .unwrap();
        let mut c = Client::new();
        c.set_viewport(1280.0, 720.0);
        c.on_message(&welcome, 0.0).unwrap();
        c.on_message(&state, 0.0).unwrap();
        c.set_keys(false, false, false, true);
        let me = |c: &mut Client| {
            let rs = c.render_state();
            let me = rs.characters.iter().find(|ch| ch.is_self).unwrap();
            (me.x, me.y)
        };
        let mut now = 0.0;
        for _ in 0..30 {
            now += 16.0;
            c.update(now);
        }
        let before = me(&mut c);
        assert!(
            before.0 > 1.5,
            "끊기기 전에는 예측으로 움직여야 함: {before:?}"
        );
        c.on_disconnect();
        for _ in 0..30 {
            now += 16.0;
            assert!(c.update(now).is_empty(), "끊긴 뒤에 보낼 메시지를 만듦");
        }
        assert_eq!(me(&mut c), before, "끊긴 뒤에도 예측으로 움직임");
        assert!(matches!(c.render_state().status, Status::Disconnected));
    }

    #[test]
    fn skipped_server_ticks_do_not_bend_the_rate_estimate() {
        let welcome = protocol::encode(&ServerMsg::Welcome {
            protocol: PROTOCOL_VERSION,
            player_id: PlayerId(1),
            room: "T".into(),
            balance: include_str!("../../../config/balance.toml").into(),
            map: include_str!("../../../maps/test.txt").into(),
            lag_ms: 0,
            jitter_ms: 0,
        })
        .unwrap();
        let mut c = Client::new();
        c.on_message(&welcome, 0.0).unwrap();
        let tick_ms = 1000.0 / 30.0;
        // 서버가 150틱째에 5틱을 건너뜀: 틱은 1만 늘고, 도착 시각은 6틱만큼 늦고, skipped가 5 늘어남
        let mut skipped = 0;
        for tick in 0..300u64 {
            if tick == 150 {
                skipped = 5;
            }
            let state = protocol::encode(&ServerMsg::State {
                tick,
                skipped,
                ack: 0,
                input_target: 3,
                me: None,
                others: vec![],
            })
            .unwrap();
            let now = (tick + skipped) as f64 * tick_ms;
            c.on_message(&state, now).unwrap();
        }
        c.update(300.0 * tick_ms);
        let rate = c.render_state().debug.server_tick_rate;
        assert!((rate - 30.0).abs() < 0.01, "서버 틱 속도 추정 {rate}");
    }

    #[test]
    fn fallback_render_json_has_every_field_of_render_state() {
        let normal: serde_json::Value =
            serde_json::from_str(&protocol::encode(&Client::new().render_state()).unwrap())
                .unwrap();
        let fallback: serde_json::Value = serde_json::from_str(FALLBACK_RENDER_JSON).unwrap();
        let keys = |v: &serde_json::Value| -> Vec<String> {
            v.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(keys(&normal), keys(&fallback));
        assert_eq!(keys(&normal["debug"]), keys(&fallback["debug"]));
    }
}
