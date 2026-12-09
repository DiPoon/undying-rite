//! 플레이어별 입력 대기열 (architecture.md 4절 "입력 처리").
//!
//! 서버 틱 하나는 입력 일련번호 하나의 칸입니다.
//! - 처음에는 `input_buffer_target`개가 쌓일 때까지 기다려서 도착 시각의 흔들림을 흡수합니다.
//! - 대기열이 비면 직전 입력을 유지합니다. 이때 그 틱을 다음 일련번호의 칸으로 치고, 그 번호의 입력이 늦게 오면 버립니다.
//!   같은 키를 누르고 있는 동안에는 서버가 쓴 입력과 클라이언트가 예측에 쓴 입력이 같아서 예측이 어긋나지 않습니다.
//!   이렇게 대신 쓰는 것이 `input_max_substitute`번 이어지면 클라이언트가 멈춘 것으로 보고, 멈춤 입력으로 바꾼 뒤
//!   버퍼를 다시 채울 때까지 기다립니다 (탭이 숨겨진 동안 캐릭터가 계속 달려가지 않게).
//! - 버퍼를 다시 채울 때는 늘려 둔 칸까지 채운 뒤 재가동하고, 그보다 많이 와 있는 입력은 앞에서 버립니다.
//!   다시 채우는 동안의 칸에는 이미 멈춤 입력을 적용했으므로, 밀린 입력을 몰아서 재생하면 실제 시간보다 빨리
//!   움직이게 됩니다(클라이언트가 일부러 멈췄다 몰아 보내 순간 속도를 두 배로 만들 수 있음).
//! - 대신 쓰기가 생기면 버퍼를 한 칸 늘립니다. 칸을 쓰지 않는 틱을 끼워 넣어야 하는데, 그 틱에 적용한 입력이 상태를
//!   바꾸면 예측이 어긋나므로, 상태가 그대로인 순간(멈춰 서 있을 때 등)을 기다렸다가 넣습니다.
//!   `input_buffer_shrink_after`초 동안 대신 쓰기가 없으면 한 칸씩 되돌립니다.
//! - 대기열이 목표보다 길면 한 틱에 둘 이상 써서 따라잡지만, 소비 여유분(틱마다 1 + 허용 비율만큼 늘고
//!   `input_burst`에서 멈춤)이 있을 때만 씁니다. 그래서 입력을 아무리 빨리 보내도 실제 시간보다 빨리 움직이지 못합니다.

use serde::Serialize;
use shared::BalanceConfig;
use shared::protocol::{MAX_INJECTED_JITTER_MS, MAX_INJECTED_RTT_MS};
use shared::sim::CharacterInput;
use std::collections::VecDeque;

/// 소비 여유분을 정수로 세는 단위 (입력 하나 = 1000)
const CREDIT_UNIT: i64 = 1000;

/// 설정에서 한 번 환산해 두는 대기열 수치
#[derive(Debug, Clone, Copy)]
pub struct QueueParams {
    pub buffer_target: usize,
    pub buffer_grow_max: usize,
    pub shrink_after_ticks: u64,
    pub max_per_tick: usize,
    pub max_substitute: u32,
    pub queue_max: usize,
    /// 건너뛴 틱의 허용량을 쓸 수 있는 시간 (틱)
    allowance_ticks: u64,
    credit_gain: i64,
    credit_cap: i64,
}

impl QueueParams {
    pub fn from_config(cfg: &BalanceConfig) -> Self {
        let n = &cfg.net;
        QueueParams {
            buffer_target: n.input_buffer_target as usize,
            buffer_grow_max: n.input_buffer_grow_max as usize,
            shrink_after_ticks: (n.input_buffer_shrink_after * f64::from(cfg.sim.tick_rate)) as u64,
            max_per_tick: n.input_max_per_tick as usize,
            max_substitute: n.input_max_substitute,
            queue_max: n.input_queue_max as usize,
            // 지연을 주입한 연결에서는 멈췄던 동안의 입력이 서버가 풀린 뒤 편도 지연만큼 더 지나야 옵니다. 그때까지 대신
            // 쓰는 칸도 있으므로 가장 긴 주입 지연에 그만큼을 더합니다.
            allowance_ticks: (f64::from(MAX_INJECTED_RTT_MS + MAX_INJECTED_JITTER_MS) / 2000.0
                * f64::from(cfg.sim.tick_rate)) as u64
                + u64::from(n.input_max_substitute),
            credit_gain: CREDIT_UNIT + (n.input_drift_allowance * CREDIT_UNIT as f64) as i64,
            credit_cap: ((n.input_burst * CREDIT_UNIT as f64) as i64).max(CREDIT_UNIT),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct QueueStats {
    /// 버퍼가 찬 뒤 대기열이 비어서 직전 입력을 대신 쓴 틱 수
    pub starved_ticks: u64,
    /// 대신 쓴 칸의 입력이 늦게 도착해서 버린 수
    pub late: u64,
    /// 대신 쓰기가 상한을 넘어 버퍼를 다시 채운 횟수
    pub rebuffers: u64,
    /// 버퍼를 한 칸 늘린 횟수와 줄인 횟수
    pub grows: u64,
    pub shrinks: u64,
    /// 한 틱에 입력을 둘 이상 쓴 틱 수
    pub catchup_ticks: u64,
    /// 대기열이 넘쳐서 버린 입력 수
    pub dropped: u64,
    /// 버퍼를 다시 채울 때 목표보다 많이 와 있어서 버린 입력 수
    pub rebuffer_dropped: u64,
    /// 일련번호가 앞서 받은 것보다 크지 않아서 버린 입력 수
    pub stale: u64,
    pub max_len: usize,
    /// 마지막 시점에 기본 목표에 더해 늘려 둔 버퍼 칸 수
    pub extra_buffer: usize,
}

#[derive(Debug, Default)]
pub struct InputQueue {
    queue: VecDeque<(u32, CharacterInput)>,
    newest_seq: u32,
    ack: u32,
    last_input: CharacterInput,
    credit: i64,
    primed: bool,
    /// 한 번이라도 버퍼를 채운 적이 있는지. 처음 채울 때는 서버가 그 입력들의 칸을 아직 하나도 쓰지 않았으므로
    /// 목표를 넘게 와 있어도 버리면 안 됩니다(버리면 클라이언트가 예측에 쓴 입력이 빠져 한 걸음 어긋납니다).
    ever_primed: bool,
    substitutes: u32,
    extra: usize,
    grow_pending: bool,
    /// 늘린 칸을 줄인 뒤, 실제 대기열도 한 칸 줄일 차례인지
    shed: bool,
    /// 서버가 건너뛴 틱 수. 그동안 실제 시간은 흘렀고 입력도 도착했으므로, 이만큼은 여유분 없이 더 따라잡을 수 있습니다.
    /// 서버가 밀린 경우에만 주고, 클라이언트가 시점을 고를 수 있는 다시 채우기에는 주지 않습니다.
    /// `allowance_until`을 지나거나 다시 채우기로 들어가면 버립니다. 시간을 두지 않으면 클라이언트가 대기열을 목표 근처로
    /// 묶어 두었다가 원하는 시점에 몰아 보내 순간 속도를 두 배로 낼 수 있습니다. 틱마다의 사용 패턴으로 일찍 버리지 않는 것은,
    /// 지연을 주입한 연결에서는 멈췄던 동안의 입력이 편도 지연만큼 늦게 와서 그 전에 버리면 수십 초 동안 늦게 적용되기 때문입니다.
    skipped_allowance: u64,
    allowance_until: u64,
    ticks: u64,
    quiet_since: u64,
    pub stats: QueueStats,
}

impl InputQueue {
    pub fn push(&mut self, seq: u32, input: CharacterInput, p: &QueueParams) {
        if seq <= self.ack {
            self.stats.late += 1;
            return;
        }
        if seq <= self.newest_seq {
            self.stats.stale += 1;
            return;
        }
        self.newest_seq = seq;
        self.queue.push_back((seq, input));
        while self.queue.len() > p.queue_max {
            self.queue.pop_front();
            self.stats.dropped += 1;
        }
        self.stats.max_len = self.stats.max_len.max(self.queue.len());
    }

    /// 서버 틱 루프가 밀려서 `n`틱을 건너뛰었을 때 부릅니다.
    pub fn skip_ticks(&mut self, n: u64, p: &QueueParams) {
        let n = n.min(p.queue_max as u64);
        self.skipped_allowance = (self.skipped_allowance + n).min(p.queue_max as u64);
        // 밀린 입력을 한 틱에 하나씩 더 쓰는 데 드는 시간(`n`틱)까지 더합니다.
        self.allowance_until = self.ticks + p.allowance_ticks + n;
    }

    /// 마지막으로 쓴 칸의 일련번호
    pub fn ack(&self) -> u32 {
        self.ack
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// 지금 모아 두려는 칸 수: 버퍼 목표에 흔들림 때문에 늘린 칸을 더한 것
    pub fn target(&self, p: &QueueParams) -> usize {
        p.buffer_target + self.extra
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// 이번 틱에 적용할 입력들. 언제나 하나 이상입니다.
    /// `backlog`는 서버가 밀려서 이 틱에 이어 곧바로 돌릴 틱 수입니다. 그동안 온 입력이 이미 대기열에 들어 있으므로,
    /// 그 틱들이 쓸 몫까지 넘을 때만 하나 더 씁니다.
    /// `is_noop(input)`은 그 입력을 지금 한 번 더 적용해도 캐릭터 상태가 그대로인지 알려 줍니다.
    pub fn take_for_tick(
        &mut self,
        p: &QueueParams,
        backlog: usize,
        is_noop: impl Fn(&CharacterInput) -> bool,
    ) -> Vec<CharacterInput> {
        self.ticks += 1;
        if self.ticks > self.allowance_until {
            self.skipped_allowance = 0;
        }
        self.credit = (self.credit + p.credit_gain).min(p.credit_cap);
        if self.ticks - self.quiet_since > p.shrink_after_ticks {
            if self.extra > 0 {
                self.extra -= 1;
                self.stats.shrinks += 1;
                // 목표만 줄이면 따라잡기는 하나 꺼낸 뒤에도 목표보다 길 때만 동작하므로, 대기열은 늘린 한 칸이 남은 채
                // 계속 한 틱 늦게 적용됩니다. 한 번은 처음 채운 뒤의 깊이(목표보다 한 칸 얕음)까지 내려가게 합니다.
                // 다시 채우는 중이면 줄어든 목표까지만 채우므로 더 뺄 칸이 없습니다.
                self.shed = self.primed;
            }
            self.quiet_since = self.ticks;
            // 조용했으므로 예전 대신 쓰기로 남은 늘릴 준비는 버립니다. 남겨 두면 한참 움직이다 멈췄을 때 늘리자마자
            // 다음 틱에 도로 줄입니다.
            self.grow_pending = false;
        }
        self.stats.extra_buffer = self.extra;

        if !self.primed {
            // 늘려 둔 칸까지 채운 뒤 재가동합니다. 늘린 이유(흔들림)는 다시 채운 뒤에도 그대로라고 봅니다.
            let full = (p.buffer_target + self.extra).max(1);
            if self.queue.len() >= full {
                self.primed = true;
                self.substitutes = 0;
                // 다시 채울 때만 버립니다. 그 입력들의 칸에는 다시 채우는 동안 이미 멈춤 입력을 적용했습니다.
                while self.ever_primed && self.queue.len() > full {
                    self.queue.pop_front();
                    self.stats.rebuffer_dropped += 1;
                }
                self.ever_primed = true;
            } else {
                self.skipped_allowance = 0;
                self.last_input.move_x = 0;
                self.last_input.move_y = 0;
                return vec![self.last_input];
            }
        }

        if self.grow_pending && self.extra < p.buffer_grow_max && is_noop(&self.last_input) {
            // 칸을 쓰지 않는 틱. 상태가 바뀌지 않으므로 클라이언트 예측과 어긋나지 않고 버퍼만 한 칸 늘어납니다.
            self.grow_pending = false;
            // 조용한 시간을 늘린 때부터 셉니다. 앞선 대신 쓰기부터 세면 늘리자마자 도로 줄일 수 있습니다.
            self.quiet_since = self.ticks;
            self.shed = false;
            self.extra += 1;
            self.stats.grows += 1;
            self.stats.extra_buffer = self.extra;
            return vec![self.last_input];
        }

        let target = self.target(p);
        let floor = if self.shed {
            target.saturating_sub(1)
        } else {
            target
        };
        let mut out = Vec::new();
        while out.len() < p.max_per_tick {
            let has_credit = self.credit >= CREDIT_UNIT;
            let use_allowance = !has_credit && !out.is_empty() && self.skipped_allowance > 0;
            if !has_credit && !use_allowance {
                break;
            }
            if !out.is_empty() && self.queue.len() <= floor + backlog {
                break;
            }
            let Some((seq, input)) = self.queue.pop_front() else {
                break;
            };
            if has_credit {
                self.credit -= CREDIT_UNIT;
            } else {
                self.skipped_allowance -= 1;
            }
            self.ack = seq;
            self.last_input = input;
            self.substitutes = 0;
            out.push(input);
        }
        if out.len() > 1 {
            self.shed = false;
        }
        if out.is_empty() {
            if !self.queue.is_empty() {
                // 여유분이 모자라 쓰지 못한 경우. 여유분은 틱마다 1 이상 늘어나므로 일어나지 않아야 합니다.
                out.push(self.last_input);
            } else if self.substitutes < p.max_substitute {
                // 다음 칸을 직전 입력으로 채웁니다. 이 칸도 실제 시간 한 틱을 쓴 것이므로 여유분을 씁니다.
                self.stats.starved_ticks += 1;
                // 한 번 굶주린 구간(입력을 다시 쓸 때까지)에서는 한 칸만 늘립니다. 늘리는 틱은 칸을 쓰지 않아 대신 쓰기 수에
                // 잡히지 않으므로, 대신 쓸 때마다 늘릴 준비를 하면 대기열이 빈 동안 "대신 쓰기 → 늘리기"가 번갈아 일어나
                // 짧은 멈춤 한 번에 상한까지 늘어납니다. 이미 상한까지 늘렸으면 표시하지 않습니다.
                if self.substitutes == 0 {
                    self.grow_pending = self.extra < p.buffer_grow_max;
                }
                self.substitutes += 1;
                self.ack = self.ack.wrapping_add(1);
                self.credit -= CREDIT_UNIT;
                self.quiet_since = self.ticks;
                out.push(self.last_input);
            } else {
                self.stats.rebuffers += 1;
                self.primed = false;
                self.skipped_allowance = 0;
                self.shed = false;
                self.last_input.move_x = 0;
                self.last_input.move_y = 0;
                out.push(self.last_input);
            }
        } else if out.len() > 1 {
            self.stats.catchup_ticks += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 대기열 로직을 보는 테스트라 버퍼 시작값은 설정 파일과 상관없이 2칸으로 고정합니다.
    fn params() -> QueueParams {
        let mut p = QueueParams::from_config(
            &BalanceConfig::from_toml_str(include_str!("../../../config/balance.toml")).unwrap(),
        );
        p.buffer_target = 2;
        p
    }

    fn input(x: i8) -> CharacterInput {
        CharacterInput {
            move_x: x,
            move_y: 0,
            aim: 0.0,
        }
    }

    /// 움직이는 중이라 어떤 입력도 상태를 바꾸는 경우
    fn take(q: &mut InputQueue, p: &QueueParams) -> Vec<CharacterInput> {
        q.take_for_tick(p, 0, |_| false)
    }

    #[test]
    fn waits_for_buffer_then_one_per_tick() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(1, input(1), &p);
        assert_eq!(
            take(&mut q, &p),
            vec![CharacterInput::default()],
            "버퍼가 차기 전에는 멈춤"
        );
        assert_eq!(q.ack(), 0);
        q.push(2, input(1), &p);
        assert_eq!(take(&mut q, &p).len(), 1);
        assert_eq!(q.ack(), 1);
        q.push(3, input(-1), &p);
        assert_eq!(take(&mut q, &p), vec![input(1)]);
        assert_eq!(q.ack(), 2);
        assert_eq!(q.stats.starved_ticks, 0);
    }

    #[test]
    fn empty_queue_repeats_last_input_in_the_next_slot() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(1, input(-1), &p);
        q.push(2, input(-1), &p);
        take(&mut q, &p);
        take(&mut q, &p);
        assert_eq!(take(&mut q, &p), vec![input(-1)]);
        assert_eq!(q.stats.starved_ticks, 1);
        assert_eq!(q.ack(), 3, "대신 쓴 틱은 3번 칸");
        // 3번이 늦게 오면 버리고, 4번부터 이어서 씁니다.
        q.push(3, input(1), &p);
        q.push(4, input(1), &p);
        assert_eq!(q.stats.late, 1);
        assert_eq!(take(&mut q, &p), vec![input(1)]);
        assert_eq!(q.ack(), 4);
    }

    #[test]
    fn long_stall_stops_the_character_and_rebuffers() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(1, input(1), &p);
        q.push(2, input(1), &p);
        take(&mut q, &p);
        take(&mut q, &p);
        for _ in 0..p.max_substitute {
            assert_eq!(take(&mut q, &p), vec![input(1)]);
        }
        assert_eq!(take(&mut q, &p), vec![input(0)], "상한을 넘으면 멈춤");
        assert_eq!(take(&mut q, &p), vec![input(0)]);
        assert_eq!(q.stats.rebuffers, 1);
        let next = q.ack() + 1;
        q.push(next, input(-1), &p);
        assert_eq!(
            take(&mut q, &p),
            vec![input(0)],
            "버퍼가 다시 찰 때까지 기다림"
        );
        q.push(next + 1, input(-1), &p);
        assert_eq!(take(&mut q, &p), vec![input(-1)]);
    }

    #[test]
    fn stale_and_duplicate_sequence_numbers_are_ignored() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(5, input(1), &p);
        q.push(5, input(-1), &p);
        q.push(3, input(-1), &p);
        assert_eq!(q.len(), 1);
        assert_eq!(q.stats.stale, 2);
    }

    #[test]
    fn buffer_grows_only_when_the_extra_tick_changes_nothing() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(1, input(1), &p);
        q.push(2, input(1), &p);
        take(&mut q, &p);
        take(&mut q, &p);
        take(&mut q, &p); // 대신 쓰기 → 늘릴 준비
        q.push(4, input(0), &p);
        q.push(5, input(0), &p);
        assert_eq!(
            take(&mut q, &p),
            vec![input(0)],
            "움직이는 중에는 늘리지 않고 칸을 씀"
        );
        assert_eq!(q.ack(), 4);
        assert_eq!(q.stats.grows, 0);
        // 멈춰 서서 한 틱을 더 넣어도 상태가 그대로일 때 칸을 쓰지 않는 틱을 넣습니다.
        assert_eq!(q.take_for_tick(&p, 0, |_| true), vec![input(0)]);
        assert_eq!(q.ack(), 4, "칸을 쓰지 않음");
        assert_eq!(q.stats.grows, 1);
        assert_eq!(q.stats.extra_buffer, 1);
    }

    #[test]
    fn one_starvation_grows_the_buffer_only_once() {
        let p = params();
        assert!(p.buffer_grow_max >= 2);
        let mut q = InputQueue::default();
        q.push(1, input(0), &p);
        q.push(2, input(0), &p);
        // 멈춰 서 있는 플레이어의 입력이 버퍼를 다 쓴 뒤 한동안 오지 않습니다.
        for _ in 0..12 {
            q.take_for_tick(&p, 0, |_| true);
        }
        assert_eq!(q.stats.grows, 1, "{:?}", q.stats);
        assert_eq!(q.stats.extra_buffer, 1);
    }

    #[test]
    fn extra_buffer_shrinks_after_quiet_period() {
        let p = params();
        let mut q = InputQueue::default();
        let mut seq = 0;
        let mut push = |q: &mut InputQueue, k: usize| {
            for _ in 0..k {
                seq += 1;
                q.push(seq, input(0), &p);
            }
        };
        push(&mut q, 2);
        take(&mut q, &p);
        take(&mut q, &p);
        take(&mut q, &p); // 대신 쓰기
        push(&mut q, 2);
        q.take_for_tick(&p, 0, |_| true); // 한 칸 늘림
        assert_eq!(q.stats.extra_buffer, 1);
        for _ in 0..(p.shrink_after_ticks + 200) {
            push(&mut q, 1);
            take(&mut q, &p);
        }
        assert_eq!(q.stats.extra_buffer, 0);
        assert_eq!(q.stats.shrinks, 1);
        assert_eq!(
            q.len(),
            p.buffer_target - 1,
            "늘렸던 칸이 따라잡기로 줄어듦"
        );
    }

    #[test]
    fn queue_returns_to_its_depth_after_growing_and_shrinking() {
        let mut p = params();
        p.buffer_target = 3;
        let mut q = InputQueue::default();
        let mut seq = 0;
        // 멈춰 서 있는 플레이어. `arrive`번 칸의 입력이 이번 틱에 옵니다.
        let mut step = |q: &mut InputQueue, arrive: u32| {
            for _ in 0..arrive {
                seq += 1;
                q.push(seq, input(0), &p);
            }
            q.take_for_tick(&p, 0, |_| true);
        };
        step(&mut q, 3);
        for _ in 0..20 {
            step(&mut q, 1);
        }
        assert_eq!(q.len(), 2, "하나 쓴 뒤의 정상 깊이");
        // 입력이 3틱 막혔다 한꺼번에 옴 → 대신 쓰기 → 버퍼를 늘림
        step(&mut q, 0);
        step(&mut q, 0);
        step(&mut q, 0);
        step(&mut q, 4);
        for _ in 0..20 {
            step(&mut q, 1);
        }
        assert_eq!((q.stats.grows, q.len()), (1, 3), "{:?}", q.stats);
        // 조용한 시간이 지나 줄인 뒤에는 대기열도 원래 깊이로 돌아옵니다.
        for _ in 0..(p.shrink_after_ticks + 200) {
            step(&mut q, 1);
        }
        assert_eq!(
            (q.stats.shrinks, q.stats.catchup_ticks, q.len()),
            (1, 1, 2),
            "{:?}",
            q.stats
        );
    }

    #[test]
    fn shrinking_while_refilling_keeps_the_normal_depth() {
        let mut p = params();
        p.buffer_target = 3;
        let mut q = InputQueue::default();
        let mut seq = 0;
        let step = |q: &mut InputQueue, seq: &mut u32, arrive: u32| {
            for _ in 0..arrive {
                *seq += 1;
                q.push(*seq, input(0), &p);
            }
            q.take_for_tick(&p, 0, |_| true);
        };
        step(&mut q, &mut seq, 3);
        for _ in 0..20 {
            step(&mut q, &mut seq, 1);
        }
        // 서 있다가 탭을 오래 숨깁니다. 대신 쓰기로 버퍼가 한 칸 늘고, 다시 채우는 동안 조용해서 도로 줄어듭니다.
        for _ in 0..(p.shrink_after_ticks * 2) {
            step(&mut q, &mut seq, 0);
        }
        assert_eq!((q.stats.grows, q.stats.shrinks), (1, 1), "{:?}", q.stats);
        // 돌아온 클라이언트는 서버가 채운 칸 다음 번호부터 보냅니다.
        seq = q.ack();
        step(&mut q, &mut seq, 3);
        assert_eq!(q.len(), 2, "다시 채운 뒤의 정상 깊이");
        step(&mut q, &mut seq, 2);
        step(&mut q, &mut seq, 0);
        assert_eq!(q.len(), 2, "{:?}", q.stats);
    }

    #[test]
    fn a_late_grow_starts_its_own_quiet_period() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(1, input(1), &p);
        q.push(2, input(1), &p);
        take(&mut q, &p);
        take(&mut q, &p);
        take(&mut q, &p); // 3번 칸을 대신 씀 → 늘릴 준비
        let mut seq = 3;
        let mut step = |q: &mut InputQueue, still: bool| {
            seq += 1;
            q.push(seq, input(1), &p);
            q.take_for_tick(&p, 0, |_| still);
        };
        // 조용한 시간이 거의 다 지난 뒤 멈춰 서면 버퍼를 늘립니다. 그때부터 다시 조용한 시간을 세므로 바로 줄이지 않습니다.
        for _ in 0..(p.shrink_after_ticks - 7) {
            step(&mut q, false);
        }
        for _ in 0..30 {
            step(&mut q, true);
        }
        assert_eq!((q.stats.grows, q.stats.shrinks), (1, 0), "{:?}", q.stats);
    }

    #[test]
    fn stale_grow_is_dropped_after_a_quiet_period() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(1, input(1), &p);
        q.push(2, input(1), &p);
        take(&mut q, &p);
        take(&mut q, &p);
        take(&mut q, &p); // 3번 칸을 대신 씀 → 늘릴 준비
        assert_eq!((q.ack(), q.stats.starved_ticks), (3, 1));
        // 조용한 시간보다 길게 쉬지 않고 움직인 뒤 멈춰 섭니다.
        let mut seq = 3;
        let mut step = |q: &mut InputQueue, still: bool| {
            seq += 1;
            q.push(seq, input(1), &p);
            q.take_for_tick(&p, 0, |_| still);
        };
        for _ in 0..(p.shrink_after_ticks + 5) {
            step(&mut q, false);
        }
        for _ in 0..10 {
            step(&mut q, true);
        }
        assert_eq!(q.stats.starved_ticks, 1, "{:?}", q.stats);
        assert_eq!((q.stats.grows, q.stats.shrinks), (0, 0), "{:?}", q.stats);
    }

    #[test]
    fn substitution_at_the_cap_does_not_regrow_after_shrinking() {
        let mut p = params();
        p.buffer_grow_max = 1;
        let mut q = InputQueue::default();
        let mut seq = 0;
        let mut push = |q: &mut InputQueue, k: usize| {
            for _ in 0..k {
                seq += 1;
                q.push(seq, input(0), &p);
            }
        };
        push(&mut q, 2);
        take(&mut q, &p);
        take(&mut q, &p);
        take(&mut q, &p); // 대신 쓰기
        push(&mut q, 2);
        q.take_for_tick(&p, 0, |_| true); // 한 칸 늘림 → 상한
        assert_eq!(q.stats.extra_buffer, 1);
        // 상한에서 또 대신 쓰기
        while !q.is_empty() {
            take(&mut q, &p);
        }
        take(&mut q, &p);
        // 조용히 기다려 한 칸 줄어든 뒤, 멈춰 서 있어도 다시 늘지 않아야 함
        for _ in 0..(p.shrink_after_ticks + 50) {
            push(&mut q, 1);
            q.take_for_tick(&p, 0, |_| true);
        }
        assert_eq!(q.stats.shrinks, 1);
        assert_eq!(q.stats.grows, 1, "{:?}", q.stats);
        assert_eq!(q.stats.extra_buffer, 0);
    }

    #[test]
    fn backlog_after_skipped_ticks_is_caught_up_quickly() {
        let p = params();
        let mut q = InputQueue::default();
        let mut seq = 0;
        let mut push = |q: &mut InputQueue, k: usize| {
            for _ in 0..k {
                seq += 1;
                q.push(seq, input(1), &p);
            }
        };
        push(&mut q, 2);
        for _ in 0..50 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        // 서버가 10틱을 건너뛰는 동안 입력 10개가 도착
        push(&mut q, 10);
        q.skip_ticks(10, &p);
        for _ in 0..12 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        assert!(q.len() <= p.buffer_target + 1, "대기열 {}", q.len());
        assert_eq!(q.stats.starved_ticks, 0);
    }

    /// 입력을 멈췄다가 한꺼번에 보내는 클라이언트. 다시 채우는 동안 서버는 멈춤 입력을 적용합니다.
    fn stall_then_burst(q: &mut InputQueue, p: &QueueParams, stall: usize, burst: usize) -> u32 {
        let mut seq = 0;
        let mut push = |q: &mut InputQueue, k: usize| {
            for _ in 0..k {
                seq += 1;
                q.push(seq, input(1), p);
            }
        };
        push(q, 2);
        for _ in 0..50 {
            take(q, p);
            push(q, 1);
        }
        for _ in 0..stall {
            take(q, p);
        }
        push(q, burst);
        seq
    }

    #[test]
    fn first_priming_keeps_every_input() {
        // 접속 직후 입력이 목표보다 많이 와 있어도 하나도 버리지 않고 차례로 씀
        let p = params();
        let mut q = InputQueue::default();
        for seq in 1..=4 {
            q.push(seq, input(1), &p);
        }
        let mut acks = Vec::new();
        for _ in 0..4 {
            take(&mut q, &p);
            acks.push(q.ack());
        }
        assert_eq!(q.stats.rebuffer_dropped, 0);
        assert_eq!(acks.first(), Some(&1), "첫 입력부터 씀: {acks:?}");
    }

    #[test]
    fn rebuffer_drops_inputs_beyond_the_target() {
        // 클라이언트→서버 방향이 15틱 멈췄다가 밀린 입력이 한꺼번에 도착
        let p = params();
        let mut q = InputQueue::default();
        stall_then_burst(&mut q, &p, 15, 15);
        assert!(q.stats.rebuffers >= 1, "{:?}", q.stats);
        take(&mut q, &p);
        assert!(
            q.len() <= p.buffer_target,
            "대기열 {} {:?}",
            q.len(),
            q.stats
        );
        assert!(q.stats.rebuffer_dropped > 0, "{:?}", q.stats);
    }

    #[test]
    fn stalling_on_purpose_does_not_buy_a_speed_burst() {
        // 34틱 멈췄다가 이동 입력 30개를 한꺼번에 보내도, 그 뒤 30틱 동안 실제 시간보다 빨리 움직이지 못함
        let p = params();
        let mut q = InputQueue::default();
        let mut seq = stall_then_burst(&mut q, &p, 34, 30);
        let mut applied = 0;
        for _ in 0..30 {
            applied += take(&mut q, &p).len();
            seq += 1;
            q.push(seq, input(1), &p);
        }
        // 여유분 상한(input_burst = 2)만큼 한 번 더 쓸 수 있는 것 말고는 틱당 하나
        assert!(applied <= 31, "30틱 동안 입력 {applied}개 적용");
    }

    #[test]
    fn rebuffer_refills_up_to_the_grown_target() {
        let p = params();
        let mut q = InputQueue::default();
        q.push(1, input(0), &p);
        q.push(2, input(0), &p);
        take(&mut q, &p);
        take(&mut q, &p);
        take(&mut q, &p); // 대신 쓰기
        q.push(4, input(0), &p);
        q.push(5, input(0), &p);
        q.take_for_tick(&p, 0, |_| true); // 한 칸 늘림
        assert_eq!(q.stats.extra_buffer, 1);
        while !q.is_empty() {
            take(&mut q, &p);
        }
        for _ in 0..=p.max_substitute {
            take(&mut q, &p);
        }
        assert_eq!(q.stats.rebuffers, 1);
        // 늘린 목표(2 + 1 = 3칸)가 찰 때까지 재가동하지 않음
        let next = q.ack() + 1;
        q.push(next, input(1), &p);
        q.push(next + 1, input(1), &p);
        assert_eq!(
            take(&mut q, &p),
            vec![input(0)],
            "2칸으로는 재가동하지 않음"
        );
        q.push(next + 2, input(1), &p);
        assert_eq!(take(&mut q, &p), vec![input(1)]);
    }

    #[test]
    fn skip_allowance_cannot_be_saved_for_later() {
        // 서버가 20틱을 건너뛴 뒤, 클라이언트가 밀린 입력을 보내지 않고 대기열을 목표+1로 유지하다가 몰아 보냄
        let p = params();
        let mut q = InputQueue::default();
        let mut seq = 0;
        let mut push = |q: &mut InputQueue, k: usize| {
            for _ in 0..k {
                seq += 1;
                q.push(seq, input(1), &p);
            }
        };
        push(&mut q, 2);
        for _ in 0..50 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        push(&mut q, 1); // 목표 + 1
        q.skip_ticks(20, &p);
        for _ in 0..100 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        push(&mut q, 30);
        let mut applied = 0;
        for _ in 0..30 {
            applied += take(&mut q, &p).len();
            push(&mut q, 1);
        }
        assert!(applied <= 31, "30틱 동안 입력 {applied}개 적용");
    }

    #[test]
    fn allowance_survives_inputs_delayed_in_flight() {
        // 지연을 주입한 연결: 서버가 10틱을 건너뛴 직후에는 그동안의 입력이 아직 오지 않아 대기열이 비어 있습니다.
        let p = params();
        let mut q = InputQueue::default();
        let mut seq = 0;
        let mut push = |q: &mut InputQueue, k: usize| {
            for _ in 0..k {
                seq += 1;
                q.push(seq, input(1), &p);
            }
        };
        push(&mut q, 2);
        for _ in 0..50 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        while !q.is_empty() {
            take(&mut q, &p);
        }
        q.skip_ticks(10, &p);
        take(&mut q, &p); // 대신 쓰기
        push(&mut q, 2); // 멈추기 전에 지연선에 있던 입력 (하나는 대신 쓴 칸의 것이라 버려짐)
        take(&mut q, &p); // 남은 하나만 쓴 틱
        push(&mut q, 12); // 멈췄던 동안의 입력이 편도 지연만큼 늦게 한꺼번에 옴
        for _ in 0..15 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        assert!(
            q.len() <= p.buffer_target + 1,
            "대기열 {}: {:?}",
            q.len(),
            q.stats
        );
    }

    #[test]
    fn alternating_empty_and_burst_cannot_hoard_the_allowance() {
        // 건너뛴 틱의 허용량을 받은 뒤, 한 틱 비우고 두 개 보내기를 되풀이해 허용량을 쥐고 있으려는 클라이언트
        let p = params();
        let mut q = InputQueue::default();
        let mut seq = 0;
        for _ in 0..2 {
            seq += 1;
            q.push(seq, input(1), &p);
        }
        for _ in 0..50 {
            take(&mut q, &p);
            seq += 1;
            q.push(seq, input(1), &p);
        }
        while !q.is_empty() {
            take(&mut q, &p);
        }
        q.skip_ticks(20, &p);
        let ticks = 600;
        let mut applied = 0usize;
        for t in 0..ticks {
            if t % 2 == 1 {
                seq = q.ack();
                for _ in 0..2 {
                    seq += 1;
                    q.push(seq, input(1), &p);
                }
            }
            applied += take(&mut q, &p).len();
        }
        // 건너뛴 20틱(그동안 캐릭터는 멈춰 있었음)과 시계 오차 여유만큼만 더 움직입니다.
        let limit = ticks as f64 * 1.01 + 20.0 + 2.0;
        assert!(
            applied as f64 <= limit,
            "{ticks}틱 동안 {applied}개 (상한 {limit})"
        );
    }

    #[test]
    fn flooding_inputs_cannot_outrun_real_time() {
        let p = params();
        let cfg =
            BalanceConfig::from_toml_str(include_str!("../../../config/balance.toml")).unwrap();
        let mut q = InputQueue::default();
        let mut seq = 0;
        let mut applied = 0usize;
        let ticks = 1800; // 30Hz에서 60초
        for _ in 0..ticks {
            // 정상의 두 배 속도로 보냄
            for _ in 0..2 {
                seq += 1;
                q.push(seq, input(1), &p);
            }
            applied += take(&mut q, &p).len();
        }
        let ratio = applied as f64 / ticks as f64;
        assert!(
            ratio <= 1.0 + cfg.net.input_drift_allowance + 0.002,
            "실제 시간 대비 {ratio}"
        );
        assert!(q.len() <= p.queue_max);
        assert!(q.stats.dropped > 0);
    }

    #[test]
    fn extra_inputs_are_caught_up_gradually() {
        let p = params();
        let mut q = InputQueue::default();
        let mut seq = 0;
        let mut push = |q: &mut InputQueue, k: usize| {
            for _ in 0..k {
                seq += 1;
                q.push(seq, input(1), &p);
            }
        };
        push(&mut q, 2);
        for _ in 0..150 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        // 클라이언트 시계가 빨라서 입력 6개를 더 보낸 상황
        push(&mut q, 6);
        let before = q.len();
        for _ in 0..300 {
            take(&mut q, &p);
            push(&mut q, 1);
        }
        assert!(q.stats.catchup_ticks >= 2, "{:?}", q.stats);
        assert!(q.len() < before, "대기열 {} → {}", before, q.len());
        assert_eq!(q.stats.starved_ticks, 0);
    }
}
