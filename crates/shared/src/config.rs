//! `config/balance.toml`의 파싱과 범위 검증. 파일을 읽는 것은 호출하는 쪽의 몫입니다.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BalanceConfig {
    pub sim: SimSection,
    pub round: RoundSection,
    pub survivor: SurvivorSection,
    pub common: CommonSection,
    pub objective: PointCountSection,
    pub restraint: PointCountSection,
    pub respawn: RespawnSection,
    pub camera: CameraSection,
    pub net: NetSection,
    pub client: ClientSection,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimSection {
    pub tick_rate: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoundSection {
    pub survivor_count: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurvivorSection {
    pub run_speed: f64,
    pub radius: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommonSection {
    pub acceleration: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointCountSection {
    pub point_count: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RespawnSection {
    pub point_count: u32,
    /// 시작·리스폰 지점이 비어 있다고 보려면 다른 캐릭터가 이 거리 밖에 있어야 합니다.
    pub occupied_distance: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraSection {
    pub view_height: f64,
    pub max_aspect_w: f64,
    pub max_aspect_h: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetSection {
    pub input_buffer_target: u32,
    pub input_buffer_grow_max: u32,
    pub input_buffer_shrink_after: f64,
    pub input_max_per_tick: u32,
    pub input_max_substitute: u32,
    pub input_drift_allowance: f64,
    pub input_burst: f64,
    pub input_queue_max: u32,
    pub max_catchup_ticks: u32,
    pub max_message_bytes: u32,
    pub max_messages_per_second: u32,
    pub message_burst: u32,
    pub send_queue_max: u32,
    pub write_timeout: f64,
    pub join_timeout: f64,
    pub idle_timeout: f64,
    pub keepalive_interval: f64,
    pub max_rooms: u32,
    pub room_idle_close: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientSection {
    pub interp_delay: f64,
    pub correction_smoothing: f64,
    pub correction_snap: f64,
    pub max_catchup_ticks: u32,
    pub max_pending_inputs: u32,
    pub ping_interval: f64,
    pub max_frame_gap: f64,
    pub interp_arrival_window: f64,
    pub interp_rate_adjust: f64,
    pub interp_starved_slowdown: f64,
    pub interp_snap: f64,
    pub rate_window: f64,
    pub rate_min_span: f64,
    pub rate_max_deviation: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigError {
    /// TOML 문법 오류, 빠진 항목, 모르는 항목, 타입 오류
    Parse(String),
    /// 범위를 벗어난 값들 (한 번에 모두 알려 줍니다)
    OutOfRange(Vec<String>),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Parse(msg) => write!(f, "설정 파일을 읽지 못했습니다: {msg}"),
            ConfigError::OutOfRange(items) => {
                write!(
                    f,
                    "설정 값이 허용 범위를 벗어났습니다: {}",
                    items.join("; ")
                )
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// 메시지 수 제한이 정상 송신량보다 이만큼은 커야 합니다 (흔들림으로 한 초에 몰리는 것을 받아 줄 여유).
const MESSAGE_RATE_MARGIN: f64 = 1.5;
/// 미확인 입력 보관 한도가 최대 지연에서 필요한 수보다 이만큼은 커야 합니다.
const PENDING_MARGIN: f64 = 1.5;
/// 흔들린 지연이 앞 메시지 때문에 더 늦춰지는 것과, 상태·지연 측정 응답 말고도 나가는 메시지(명단 등)를 받으려고 둔 여유
const SEND_QUEUE_MARGIN: f64 = 1.5;

struct RangeCheck(Vec<String>);

impl RangeCheck {
    fn f(&mut self, name: &str, v: f64, min: f64, max: f64) {
        if !(v.is_finite() && v >= min && v <= max) {
            self.0.push(format!("{name} = {v} (허용 {min} ~ {max})"));
        }
    }
    fn u(&mut self, name: &str, v: u32, min: u32, max: u32) {
        if v < min || v > max {
            self.0.push(format!("{name} = {v} (허용 {min} ~ {max})"));
        }
    }
}

impl BalanceConfig {
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let cfg: BalanceConfig =
            toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut c = RangeCheck(Vec::new());
        c.u("sim.tick_rate", self.sim.tick_rate, 10, 120);
        c.u("round.survivor_count", self.round.survivor_count, 1, 8);
        c.f("survivor.run_speed", self.survivor.run_speed, 0.1, 20.0);
        // 반지름이 0.5 이상이면 폭 1칸 통로를 지나갈 수 없습니다.
        c.f("survivor.radius", self.survivor.radius, 0.05, 0.49);
        c.f("common.acceleration", self.common.acceleration, 1.0, 1000.0);
        c.u("objective.point_count", self.objective.point_count, 0, 64);
        c.u("restraint.point_count", self.restraint.point_count, 0, 64);
        c.u("respawn.point_count", self.respawn.point_count, 1, 64);
        c.f(
            "respawn.occupied_distance",
            self.respawn.occupied_distance,
            0.0,
            10.0,
        );
        c.f("camera.view_height", self.camera.view_height, 4.0, 200.0);
        c.f("camera.max_aspect_w", self.camera.max_aspect_w, 1.0, 100.0);
        c.f("camera.max_aspect_h", self.camera.max_aspect_h, 1.0, 100.0);
        let n = &self.net;
        c.u("net.input_buffer_target", n.input_buffer_target, 0, 30);
        c.u("net.input_buffer_grow_max", n.input_buffer_grow_max, 0, 30);
        c.f(
            "net.input_buffer_shrink_after",
            n.input_buffer_shrink_after,
            0.5,
            600.0,
        );
        // 아래 세 값과 input_queue_max의 교차 검사는 모두 따라잡기를 살려 두기 위한 것입니다. 따라잡기가 없으면
        // 클라이언트 시계가 조금만 빨라도 대기열이 상한까지 찬 뒤 오래된 입력을 버려 예측이 어긋납니다.
        // 한 틱에 입력을 둘 이상 쓸 수 있어야 하고, 여유분이 입력 두 개분은 모여야 하며, 그 여유분이 쌓여야 합니다.
        c.u("net.input_max_per_tick", n.input_max_per_tick, 2, 8);
        c.u("net.input_max_substitute", n.input_max_substitute, 0, 60);
        c.f(
            "net.input_drift_allowance",
            n.input_drift_allowance,
            0.001,
            0.2,
        );
        c.f("net.input_burst", n.input_burst, 2.0, 30.0);
        c.u("net.input_queue_max", n.input_queue_max, 1, 1000);
        // 버퍼를 늘린 목표보다 대기열이 길어질 수 있어야 그 목표를 넘은 입력을 따라잡을 수 있습니다.
        // 범위를 벗어난 큰 값이어도 넘치지 않게 u64로 더합니다.
        let grown = u64::from(n.input_buffer_target) + u64::from(n.input_buffer_grow_max);
        if u64::from(n.input_queue_max) <= grown {
            c.0.push(format!(
                "net.input_queue_max = {}는 net.input_buffer_target + net.input_buffer_grow_max = {grown}보다 커야 합니다",
                n.input_queue_max
            ));
        }
        c.u("net.max_catchup_ticks", n.max_catchup_ticks, 1, 60);
        c.u("net.max_message_bytes", n.max_message_bytes, 256, 1 << 20);
        c.u(
            "net.max_messages_per_second",
            n.max_messages_per_second,
            10,
            10_000,
        );
        c.u("net.message_burst", n.message_burst, 1, 1_000_000);
        if n.message_burst < n.max_messages_per_second {
            c.0.push(format!(
                "net.message_burst = {}는 net.max_messages_per_second = {} 이상이어야 합니다",
                n.message_burst, n.max_messages_per_second
            ));
        }
        c.u("net.send_queue_max", n.send_queue_max, 8, 100_000);
        c.f("net.write_timeout", n.write_timeout, 0.1, 60.0);
        c.f("net.join_timeout", n.join_timeout, 0.5, 120.0);
        c.f("net.idle_timeout", n.idle_timeout, 1.0, 120.0);
        c.f("net.keepalive_interval", n.keepalive_interval, 0.1, 60.0);
        // Pong 하나가 조금 늦어도 끊지 않도록, 시간 제한 안에 Ping이 두 번은 나가야 합니다.
        if n.keepalive_interval * 2.0 > n.idle_timeout {
            c.0.push(format!(
                "net.keepalive_interval = {}의 두 배가 net.idle_timeout = {}보다 크면 살아 있는 연결도 끊길 수 있습니다",
                n.keepalive_interval, n.idle_timeout
            ));
        }
        c.u("net.max_rooms", n.max_rooms, 1, 10_000);
        c.f("net.room_idle_close", n.room_idle_close, 0.5, 600.0);
        let cl = &self.client;
        c.f("client.interp_delay", cl.interp_delay, 0.0, 2.0);
        c.f(
            "client.correction_smoothing",
            cl.correction_smoothing,
            0.0,
            2.0,
        );
        c.f("client.correction_snap", cl.correction_snap, 0.001, 100.0);
        c.u("client.max_catchup_ticks", cl.max_catchup_ticks, 1, 120);
        // 서버가 감당하는 가장 긴 멈춤(늘린 버퍼 + 대신 쓰기)을 한 번에 따라잡을 수 있어야 합니다. 모자라면 멈춘 시간을 버려
        // 서버 대기열이 목표보다 얕아지고 대신 쓰기가 잦아집니다. 큰 값이어도 넘치지 않게 u64로 더합니다.
        let longest = u64::from(n.input_buffer_target)
            + u64::from(n.input_buffer_grow_max)
            + u64::from(n.input_max_substitute);
        if u64::from(cl.max_catchup_ticks) < longest {
            c.0.push(format!(
                "client.max_catchup_ticks = {}는 net.input_buffer_target + net.input_buffer_grow_max + net.input_max_substitute = {longest} 이상이어야 합니다",
                cl.max_catchup_ticks
            ));
        }
        c.u(
            "client.max_pending_inputs",
            cl.max_pending_inputs,
            1,
            10_000,
        );
        // 확인을 기다리는 입력은 대략 (왕복 지연 × 틱레이트 + 서버의 입력 버퍼)개입니다. 보관 한도가 이보다 작으면
        // 가장 오래된 미확인 입력이 버려져, 큰 지연 시험에서 움직이는 동안 보정이 계속 생깁니다.
        let max_rtt_s = f64::from(
            crate::protocol::MAX_INJECTED_RTT_MS + crate::protocol::MAX_INJECTED_JITTER_MS,
        ) / 1000.0;
        let pending = max_rtt_s * f64::from(self.sim.tick_rate)
            + f64::from(n.input_buffer_target)
            + f64::from(n.input_buffer_grow_max);
        let pending_required = libm::ceil(pending * PENDING_MARGIN);
        if f64::from(cl.max_pending_inputs) < pending_required {
            c.0.push(format!(
                "client.max_pending_inputs = {}가 최대 주입 지연에서 확인을 기다리는 입력 수({pending:.0})에 여유를 둔 {pending_required}보다 작습니다",
                cl.max_pending_inputs
            ));
        }
        c.f("client.ping_interval", cl.ping_interval, 0.05, 60.0);
        c.f("client.max_frame_gap", cl.max_frame_gap, 0.1, 10.0);
        c.f(
            "client.interp_arrival_window",
            cl.interp_arrival_window,
            0.2,
            30.0,
        );
        c.f("client.interp_rate_adjust", cl.interp_rate_adjust, 0.0, 0.5);
        c.f(
            "client.interp_starved_slowdown",
            cl.interp_starved_slowdown,
            0.0,
            0.9,
        );
        c.f("client.interp_snap", cl.interp_snap, 0.05, 10.0);
        c.f("client.rate_window", cl.rate_window, 1.0, 120.0);
        c.f("client.rate_min_span", cl.rate_min_span, 0.1, 120.0);
        if cl.rate_min_span > cl.rate_window {
            c.0.push(format!(
                "client.rate_min_span = {}는 client.rate_window = {} 이하여야 합니다",
                cl.rate_min_span, cl.rate_window
            ));
        }
        c.f("client.rate_max_deviation", cl.rate_max_deviation, 0.0, 0.2);
        for check in [self.check_message_limit(n), self.check_send_queue(n)] {
            if let Err(m) = check {
                c.0.push(m);
            }
        }
        if c.0.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::OutOfRange(c.0))
        }
    }

    /// 방 정원. 살인마는 언제나 1명입니다.
    pub fn room_capacity(&self) -> usize {
        self.round.survivor_count as usize + 1
    }

    /// 이 설정의 정상 클라이언트가 초당 보내는 메시지 수: 틱마다 입력 하나(서버 틱 속도 보정으로 최대
    /// `rate_max_deviation`만큼 더), 지연 측정, 서버 Ping에 대한 Pong(메시지 수 제한은 제어 프레임도 셉니다).
    /// `keepalive_interval`은 Ping을 실제로 보내는 서버의 값입니다.
    pub fn normal_messages_per_second(&self, keepalive_interval: f64) -> f64 {
        f64::from(self.sim.tick_rate) * (1.0 + self.client.rate_max_deviation)
            + 1.0 / self.client.ping_interval
            + 1.0 / keepalive_interval
    }

    /// 실제로 쓰이는 송신 대기열(`running.send_queue_max`)이 가장 긴 주입 지연과 밀린 틱을 몰아 보내는 것을 견디는지.
    /// 지연선은 메시지를 들어오는 채널에서 꺼낼 때 도착 시각을 정하므로, 편도 지연 동안 보낸 메시지는 지연 중인 대기열
    /// (`send_queue_max`개) 하나가 모두 담아야 합니다. 모자라면 들어오는 채널까지 밀려 차고, 방이 그 플레이어를 내보내므로
    /// 정상 연결도 쫓겨납니다. `check_message_limit`처럼 시작 때의 연결 제한값으로 검사합니다.
    pub fn check_send_queue(&self, running: &NetSection) -> Result<(), String> {
        let one_way_max_s = f64::from(
            crate::protocol::MAX_INJECTED_RTT_MS + crate::protocol::MAX_INJECTED_JITTER_MS,
        ) / 2.0
            / 1000.0;
        // 서버가 한 연결에 초당 보내는 수: 틱마다 상태, 그리고 지연 측정마다 응답
        let per_second = f64::from(self.sim.tick_rate) + 1.0 / self.client.ping_interval;
        let in_delay = one_way_max_s * per_second;
        let burst = f64::from(self.net.max_catchup_ticks);
        let required = libm::ceil(in_delay.max(burst) * SEND_QUEUE_MARGIN);
        if f64::from(running.send_queue_max) < required {
            Err(format!(
                "net.send_queue_max = {}가 최대 주입 지연이나 한 번에 따라잡는 틱 수에 여유를 둔 {required}보다 작습니다",
                running.send_queue_max
            ))
        } else {
            Ok(())
        }
    }

    /// 실제로 쓰이는 연결 제한값 `running`(메시지 수 한도와 Ping 간격)이 이 설정의 정상 송신량을 넉넉히 받는지.
    /// 모자라면 모든 연결이 곧 끊깁니다. 서버는 연결 제한값을 시작할 때 한 번만 읽으므로, 실행 중 다시 읽은 설정은
    /// 그 파일의 `[net]`이 아니라 시작 때의 값으로 이 검사를 해야 합니다.
    pub fn check_message_limit(&self, running: &NetSection) -> Result<(), String> {
        let limit = running.max_messages_per_second;
        let normal = self.normal_messages_per_second(running.keepalive_interval);
        let required = libm::ceil(normal * MESSAGE_RATE_MARGIN);
        if f64::from(limit) < required {
            Err(format!(
                "메시지 수 한도 {limit}가 정상 클라이언트의 초당 메시지 수({normal:.1})에 여유를 둔 {required}보다 작습니다 (net.max_messages_per_second)"
            ))
        } else {
            Ok(())
        }
    }
}

/// 규칙 코드가 쓰는 틱 단위 수치. 초 단위 설정값을 한 번만 환산해 둡니다.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimParams {
    pub tick_rate: u32,
    /// 한 틱의 속도 상한 (m/틱)
    pub run_speed: f64,
    /// 한 틱에 바뀔 수 있는 속도의 크기 (m/틱²)
    pub acceleration: f64,
    pub radius: f64,
}

impl SimParams {
    pub fn from_config(cfg: &BalanceConfig) -> Self {
        let tr = f64::from(cfg.sim.tick_rate);
        SimParams {
            tick_rate: cfg.sim.tick_rate,
            run_speed: cfg.survivor.run_speed / tr,
            acceleration: cfg.common.acceleration / (tr * tr),
            radius: cfg.survivor.radius,
        }
    }

    pub fn tick_ms(&self) -> f64 {
        1000.0 / f64::from(self.tick_rate)
    }

    pub fn seconds_to_ticks(&self, seconds: f64) -> f64 {
        seconds * f64::from(self.tick_rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = include_str!("../../../config/balance.toml");

    #[test]
    fn repository_config_is_valid() {
        let cfg = BalanceConfig::from_toml_str(REAL).unwrap();
        assert_eq!(cfg.sim.tick_rate, 30);
        assert_eq!(cfg.room_capacity(), 4);
    }

    #[test]
    fn out_of_range_values_are_all_reported() {
        let text = REAL
            .replace("tick_rate = 30", "tick_rate = 5")
            .replace("radius = 0.35", "radius = 0.8");
        match BalanceConfig::from_toml_str(&text) {
            Err(ConfigError::OutOfRange(items)) => {
                assert_eq!(items.len(), 2, "{items:?}");
                assert!(items[0].contains("sim.tick_rate"));
                assert!(items[1].contains("survivor.radius"));
            }
            other => panic!("범위 오류가 나야 합니다: {other:?}"),
        }
    }

    #[test]
    fn unknown_and_missing_fields_are_rejected() {
        let typo = REAL.replace("run_speed", "run_sped");
        assert!(matches!(
            BalanceConfig::from_toml_str(&typo),
            Err(ConfigError::Parse(_))
        ));
        let missing = REAL.replace("acceleration = 40.0", "");
        assert!(matches!(
            BalanceConfig::from_toml_str(&missing),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn message_limit_must_cover_a_normal_client() {
        // 허용 범위 안의 값끼리라도, 틱레이트 120에서 기본 메시지 제한 120이면 정상 클라이언트가 끊깁니다.
        let text = REAL.replace("tick_rate = 30", "tick_rate = 120");
        match BalanceConfig::from_toml_str(&text) {
            Err(ConfigError::OutOfRange(items)) => {
                assert!(
                    items
                        .iter()
                        .any(|m| m.contains("net.max_messages_per_second")),
                    "{items:?}"
                );
            }
            other => panic!("교차 검사 오류가 나야 합니다: {other:?}"),
        }
    }

    #[test]
    fn message_limit_uses_the_running_keepalive() {
        // 다시 읽은 파일의 Ping 간격(1초)이 아니라 서버가 실제로 쓰는 간격(0.1초)의 Pong까지 세어야 합니다.
        let cfg = BalanceConfig::from_toml_str(REAL).unwrap();
        let mut running = cfg.net.clone();
        running.max_messages_per_second = 60;
        running.keepalive_interval = 1.0;
        assert!(cfg.check_message_limit(&running).is_ok());
        running.keepalive_interval = 0.1;
        assert!(cfg.check_message_limit(&running).is_err());
    }

    #[test]
    fn catch_up_must_cover_the_longest_stall_the_server_absorbs() {
        let text = REAL.replace("max_catchup_ticks = 11 ", "max_catchup_ticks = 10 ");
        match BalanceConfig::from_toml_str(&text) {
            Err(ConfigError::OutOfRange(items)) => {
                assert!(
                    items.iter().any(|m| m.contains("client.max_catchup_ticks")),
                    "{items:?}"
                );
            }
            other => panic!("교차 검사 오류가 나야 합니다: {other:?}"),
        }
    }

    #[test]
    fn send_queue_must_cover_injected_delay_and_catch_up() {
        // 리뷰에서 실제 지연선으로 쫓겨나는 것을 확인한 값
        let small = REAL.replace("send_queue_max = 256", "send_queue_max = 40");
        let burst = REAL
            .replace("send_queue_max = 256", "send_queue_max = 64")
            .replace("max_catchup_ticks = 5 ", "max_catchup_ticks = 60 ");
        for text in [small, burst] {
            match BalanceConfig::from_toml_str(&text) {
                Err(ConfigError::OutOfRange(items)) => assert!(
                    items.iter().any(|m| m.contains("net.send_queue_max")),
                    "{items:?}"
                ),
                other => panic!("교차 검사 오류가 나야 합니다: {other:?}"),
            }
        }
    }

    #[test]
    fn keepalive_must_fit_twice_in_idle_timeout() {
        let text = REAL.replace("keepalive_interval = 1.0", "keepalive_interval = 3.0");
        match BalanceConfig::from_toml_str(&text) {
            Err(ConfigError::OutOfRange(items)) => {
                assert!(
                    items.iter().any(|m| m.contains("net.keepalive_interval")),
                    "{items:?}"
                );
            }
            other => panic!("교차 검사 오류가 나야 합니다: {other:?}"),
        }
    }

    /// 설정 파일의 항목 이름(`구역.이름`) 목록의 해시
    fn schema_hash(text: &str) -> u64 {
        fn collect(prefix: &str, table: &toml::Table, out: &mut Vec<String>) {
            for (k, v) in table {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                match v.as_table() {
                    Some(t) => collect(&key, t, out),
                    None => out.push(key),
                }
            }
        }
        let table: toml::Table = text.parse().unwrap();
        let mut keys = Vec::new();
        collect("", &table, &mut keys);
        keys.sort();
        let mut h = crate::hash::StateHasher::default();
        for b in keys.join("\n").bytes() {
            h.u64(u64::from(b));
        }
        h.finish()
    }

    #[test]
    fn protocol_version_follows_config_schema() {
        assert_eq!(
            (
                crate::protocol::PROTOCOL_VERSION,
                format!("{:016x}", schema_hash(REAL))
            ),
            (6, "51471a2adac55f72".to_string()),
            "설정 항목이 바뀌었으면 protocol.rs의 PROTOCOL_VERSION을 올리고 이 시험의 두 값을 함께 고치세요"
        );
    }

    /// Windows 쪽 편집기 가운데는 UTF-8 파일 맨 앞에 BOM을 붙이는 것이 있습니다. toml이 받아 주는지 확인해 둡니다.
    #[test]
    fn leading_bom_is_ignored() {
        assert!(BalanceConfig::from_toml_str(&format!("\u{feff}{REAL}")).is_ok());
    }

    #[test]
    fn huge_values_are_errors_not_panics() {
        let text = REAL
            .replace(
                "input_buffer_target = 3",
                "input_buffer_target = 4294967295",
            )
            .replace(
                "input_buffer_grow_max = 4",
                "input_buffer_grow_max = 4294967295",
            );
        assert!(matches!(
            BalanceConfig::from_toml_str(&text),
            Err(ConfigError::OutOfRange(_))
        ));
    }

    #[test]
    fn seconds_are_converted_to_ticks_once() {
        let cfg = BalanceConfig::from_toml_str(REAL).unwrap();
        let p = SimParams::from_config(&cfg);
        assert!((p.run_speed - 4.0 / 30.0).abs() < 1e-12);
        assert!((p.acceleration - 40.0 / 900.0).abs() < 1e-12);
    }
}
