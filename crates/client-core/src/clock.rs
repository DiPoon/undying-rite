//! 서버 시각 추정과 보간에 쓰는 재생 시간축. 시계를 직접 읽지 않고 호출하는 쪽이 넘긴 `now_ms`만 씁니다.

use std::collections::VecDeque;

/// 지연 측정 응답으로 왕복 지연과 서버 틱을 추정합니다.
/// 최근 표본 중 왕복 지연이 가장 짧은 것을 믿습니다. 흔들림으로 늦어진 표본일수록 추정이 틀리기 때문입니다.
#[derive(Debug, Default)]
pub struct ServerClock {
    samples: VecDeque<ClockSample>,
    smoothed_rtt_ms: Option<f64>,
    last_rtt_ms: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
struct ClockSample {
    rtt_ms: f64,
    /// 응답을 받은 클라이언트 시각과, 그 순간의 서버 틱 추정값
    recv_ms: f64,
    server_tick_at_recv: f64,
}

const CLOCK_SAMPLES: usize = 16;
const RTT_SMOOTHING: f64 = 0.2;
/// 이보다 짧은 간격으로 이어서 온 상태는 한 묶음(밀렸다 몰려 온 것)으로 봅니다. 틱 속도 추정은 제때 온 마지막 것만 표본으로
/// 쓰고, 보간 재생은 묶음이 길 때만 마지막 것 하나로 합칩니다.
const BURST_MS: f64 = 5.0;

impl ServerClock {
    /// `rate`는 클라이언트 시계 1ms당 서버 틱 수입니다 (`RateEstimator`).
    pub fn on_pong(&mut self, client_time: f64, server_tick: f64, now_ms: f64, rate: f64) {
        let rtt = now_ms - client_time;
        if !rtt.is_finite() || rtt < 0.0 || !server_tick.is_finite() {
            return;
        }
        self.last_rtt_ms = Some(rtt);
        self.smoothed_rtt_ms = Some(match self.smoothed_rtt_ms {
            None => rtt,
            Some(s) => s + (rtt - s) * RTT_SMOOTHING,
        });
        self.samples.push_back(ClockSample {
            rtt_ms: rtt,
            recv_ms: now_ms,
            server_tick_at_recv: server_tick + rtt * 0.5 * rate,
        });
        while self.samples.len() > CLOCK_SAMPLES {
            self.samples.pop_front();
        }
    }

    pub fn rtt_ms(&self) -> Option<f64> {
        self.smoothed_rtt_ms
    }

    pub fn last_rtt_ms(&self) -> Option<f64> {
        self.last_rtt_ms
    }

    /// 지금 서버가 진행 중인 틱의 추정값 (소수 포함). 표본 이후의 시간은 `rate`로 외삽합니다.
    pub fn server_tick(&self, now_ms: f64, rate: f64) -> Option<f64> {
        let best = self
            .samples
            .iter()
            .min_by(|a, b| a.rtt_ms.total_cmp(&b.rtt_ms))?;
        Some(best.server_tick_at_recv + (now_ms - best.recv_ms) * rate)
    }
}

/// 다른 캐릭터를 그릴 시각. 상태 메시지가 도착한 시각을 기준으로, 가장 빨리 도착한 쪽에 맞춘 시간축에서
/// 보간 지연만큼 뒤를 재생합니다. 목표에서 벗어나면 재생 속도를 조금만 바꿔 천천히 따라가서 화면이 튀지 않게 합니다.
#[derive(Debug)]
pub struct Playback {
    params: PlaybackParams,
    arrivals: VecDeque<(f64, f64)>,
    /// 지금 이어지는 묶음(`BURST_MS` 안에 잇따라 온 상태)이 `arrivals` 끝에서 차지하는 개수와 그 첫 틱
    burst: (usize, f64),
    tick: Option<f64>,
}

/// `config/balance.toml`의 `[client]` 값을 ms와 틱으로 한 번 환산해 둔 것
#[derive(Debug, Clone, Copy)]
pub struct PlaybackParams {
    /// 재생 시각을 정할 때 보는 최근 도착 기록의 길이
    pub arrival_window_ms: f64,
    /// 재생 속도를 바꿀 수 있는 폭 (±비율)
    pub rate_adjust: f64,
    /// 이미 가장 새 상태를 지나쳐 멈춰 있을 때 늦출 수 있는 폭 (비율)
    pub starved_slowdown: f64,
    /// 목표와 이만큼 넘게 벌어지면 따라가지 않고 바로 맞춤 (틱)
    pub snap_ticks: f64,
    /// 재생 시각은 가장 새 상태보다 이만큼 넘게 뒤로 가지 않음 (틱). 보간용 상태 보관 개수가 이 값을 전제로 정해집니다.
    pub max_behind_ticks: f64,
}

impl Playback {
    pub fn new(params: PlaybackParams) -> Self {
        Playback {
            params,
            arrivals: VecDeque::new(),
            burst: (0, 0.0),
            tick: None,
        }
    }

    pub fn on_state(&mut self, tick: u64, now_ms: f64) {
        let t = tick as f64;
        let same_burst = self
            .arrivals
            .back()
            .is_some_and(|last| now_ms - last.0 < BURST_MS);
        self.burst = if same_burst {
            (self.burst.0 + 1, self.burst.1)
        } else {
            (1, t)
        };
        self.arrivals.push_back((now_ms, t));
        // 짧게 막혔다 몰려 온 것은 흔들림이므로 모두 남겨, 그만큼 재생을 늦춥니다. 길게 막혔던 묶음은 앞의 늦은 것까지
        // 남기면 재생 목표가 막히기 직전으로 끌려가서, 그 기록이 창에서 빠질 때까지 상대를 늦게 그리다가 한 번에 건너뜁니다.
        // 그때는 제때 온 마지막 것만 남깁니다.
        let (len, first) = self.burst;
        if t - first > self.params.snap_ticks {
            let keep = self.arrivals.len().saturating_sub(len);
            self.arrivals.truncate(keep);
            self.arrivals.push_back((now_ms, t));
            self.burst.0 = 1;
        }
        while let Some(&(t, _)) = self.arrivals.front() {
            if now_ms - t > self.params.arrival_window_ms && self.arrivals.len() > 1 {
                self.arrivals.pop_front();
            } else {
                break;
            }
        }
    }

    /// 가장 빨리 도착한 쪽보다 `delay_ticks`만큼 뒤, 그리고 창 안에서 가장 늦게 도착한 상태보다도 한 틱 뒤.
    /// 한 틱을 더 두는 것은 보간하려면 재생 시각 뒤에 상태가 하나 더 있어야 하기 때문입니다.
    /// 도착이 고르면 설정한 지연 그대로이고, 흔들림이 크면 그만큼만 더 늦춰 끊기지 않게 합니다.
    /// `rate`는 클라이언트 시계 1ms당 서버 틱 수입니다 (`RateEstimator`).
    fn target(&self, now_ms: f64, rate: f64, delay_ticks: f64) -> Option<f64> {
        let mut offsets = self.arrivals.iter().rev().map(|&(t, k)| k - t * rate);
        let newest = offsets.next()?;
        let (mut earliest, mut latest) = (newest, newest);
        for o in offsets {
            // 뒤에 온 상태보다 이만큼 넘게 늦었으면 서버나 망이 막혔다 풀린 것이라 흔들림으로 보지 않습니다. 남기면 재생 목표가
            // 막히기 직전으로 끌려가서, 그 기록이 창에서 빠질 때까지 상대를 늦게 그리다가 한 번에 건너뜁니다.
            if earliest - o > self.params.snap_ticks {
                continue;
            }
            earliest = earliest.max(o);
            latest = latest.min(o);
        }
        Some(now_ms * rate + (earliest - delay_ticks).min(latest - 1.0))
    }

    /// `newest_tick`은 지금까지 받은 가장 새 상태의 틱입니다.
    pub fn advance(
        &mut self,
        now_ms: f64,
        dt_ms: f64,
        rate: f64,
        delay_ticks: f64,
        newest_tick: Option<u64>,
    ) {
        let Some(target) = self.target(now_ms, rate, delay_ticks) else {
            return;
        };
        // 서버에서 오는 방향이 몇 초 멈췄다가 상태가 한꺼번에 오면, 창 안의 도착이 전부 그 묶음이라 목표가 묶음의
        // 가장 오래된 틱까지 끌려갑니다. 그 틱은 이미 보관 개수 밖으로 밀려났을 수 있어서 아래를 자릅니다.
        let floor = newest_tick.map_or(f64::NEG_INFINITY, |n| {
            n as f64 - self.params.max_behind_ticks
        });
        let target = target.max(floor);
        let next = match self.tick {
            None => target,
            Some(t) => {
                let dt_ticks = dt_ms * rate;
                let t = t + dt_ticks;
                let err = target - t;
                if err.abs() > self.params.snap_ticks {
                    target
                } else {
                    let starved = newest_tick.is_some_and(|n| t > n as f64);
                    let down = if starved {
                        self.params.starved_slowdown
                    } else {
                        self.params.rate_adjust
                    };
                    t + err.clamp(-dt_ticks * down, dt_ticks * self.params.rate_adjust)
                }
            }
        };
        self.tick = Some(next.max(floor));
    }

    pub fn tick(&self) -> Option<f64> {
        self.tick
    }

    /// 창 안에서 가장 빨리 온 상태와 가장 늦게 온 상태의 도착 시각 차이 (틱). 보간 지연보다 크면 끊김이 생깁니다.
    pub fn arrival_spread_ticks(&self, rate: f64) -> f64 {
        let offsets = self.arrivals.iter().map(|&(t, k)| k - t * rate);
        match (
            offsets.clone().max_by(|a, b| a.total_cmp(b)),
            offsets.min_by(|a, b| a.total_cmp(b)),
        ) {
            (Some(hi), Some(lo)) => hi - lo,
            _ => 0.0,
        }
    }
}

/// 서버 틱이 클라이언트 시계로 얼마나 빨리 가는지 (1ms당 틱 수). 두 기계의 시계는 빠르기가 조금씩 다르고,
/// 이 개발 환경에서는 WSL 시계가 Windows 시계보다 약 2.5% 느렸습니다. 로컬 예측 틱과 보간 재생을 명목 틱레이트가 아니라
/// 이 값으로 진행해야 서버가 입력을 쓰는 속도와 클라이언트가 입력을 만드는 속도가 같아집니다.
/// 최근 상태들의 (도착 시각, 틱)에 직선을 맞춘 기울기이고, 표본이 모자라면 명목값을 씁니다.
#[derive(Debug)]
pub struct RateEstimator {
    params: RateParams,
    samples: VecDeque<(f64, f64)>,
}

/// `config/balance.toml`의 `[client]` 값을 ms로 한 번 환산해 둔 것
#[derive(Debug, Clone, Copy)]
pub struct RateParams {
    pub window_ms: f64,
    /// 기록이 이보다 짧으면 명목값을 씀
    pub min_span_ms: f64,
    /// 명목값에서 이보다 많이 벗어난 추정은 측정 오류로 보고 잘라 냄 (비율)
    pub max_deviation: f64,
}

impl RateEstimator {
    pub fn new(params: RateParams) -> Self {
        RateEstimator {
            params,
            samples: VecDeque::new(),
        }
    }

    pub fn push(&mut self, now_ms: f64, tick: u64) {
        // 서버에서 오는 방향이 잠깐 막혔다 풀리면 밀린 상태가 거의 같은 시각에 몰려 옵니다. 제때 온 것은 그중 마지막뿐이라,
        // 모두 넣으면 도착 시각은 같고 틱만 다른 점들이 기울기를 끌어당겨 약 10초 동안 속도 추정이 틀어집니다.
        if let Some(last) = self.samples.back_mut()
            && now_ms - last.0 < BURST_MS
        {
            if tick as f64 > last.1 {
                *last = (now_ms, tick as f64);
            }
            return;
        }
        self.samples.push_back((now_ms, tick as f64));
        while self.samples.len() > 2
            && self
                .samples
                .front()
                .is_some_and(|&(t, _)| now_ms - t > self.params.window_ms)
        {
            self.samples.pop_front();
        }
    }

    pub fn ticks_per_ms(&self, nominal: f64) -> f64 {
        let (Some(&(first, _)), Some(&(last, _))) = (self.samples.front(), self.samples.back())
        else {
            return nominal;
        };
        if last - first < self.params.min_span_ms {
            return nominal;
        }
        let n = self.samples.len() as f64;
        let mean_t = self.samples.iter().map(|&(t, _)| t).sum::<f64>() / n;
        let mean_k = self.samples.iter().map(|&(_, k)| k).sum::<f64>() / n;
        let (mut num, mut den) = (0.0, 0.0);
        for &(t, k) in &self.samples {
            num += (t - mean_t) * (k - mean_k);
            den += (t - mean_t) * (t - mean_t);
        }
        let slope = num / den;
        if !slope.is_finite() {
            return nominal;
        }
        slope.clamp(
            nominal * (1.0 - self.params.max_deviation),
            nominal * (1.0 + self.params.max_deviation),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playback() -> Playback {
        Playback::new(PlaybackParams {
            arrival_window_ms: 2000.0,
            rate_adjust: 0.1,
            starved_slowdown: 0.5,
            snap_ticks: 10.0,
            max_behind_ticks: 63.0,
        })
    }

    fn rate() -> RateEstimator {
        RateEstimator::new(RateParams {
            window_ms: 10_000.0,
            min_span_ms: 2_000.0,
            max_deviation: 0.05,
        })
    }

    #[test]
    fn clock_prefers_lowest_rtt_sample() {
        let mut c = ServerClock::default();
        let tick_ms = 1000.0 / 30.0;
        // 서버 틱 = now_ms / tick_ms + 100 이 참값. 편도 지연이 대칭인 표본과 응답만 늦은 표본
        let rate = 1.0 / tick_ms;
        c.on_pong(0.0, (50.0) / tick_ms + 100.0, 100.0, rate);
        c.on_pong(1000.0, (1050.0) / tick_ms + 100.0, 1300.0, rate);
        let est = c.server_tick(2000.0, rate).unwrap();
        assert!((est - (2000.0 / tick_ms + 100.0)).abs() < 1e-9, "{est}");
        assert!(c.rtt_ms().unwrap() > 100.0);
    }

    #[test]
    fn rate_follows_a_server_clock_that_runs_slow() {
        let mut r = rate();
        let nominal = 30.0 / 1000.0;
        assert_eq!(r.ticks_per_ms(nominal), nominal, "표본이 없으면 명목값");
        // 서버가 클라이언트 시계로 초당 29.25틱을 돌고, 도착 시각이 ±15ms 흔들림
        let mut rng = shared::rng::Rng::new(1, 1);
        for tick in 0..600u64 {
            let now = tick as f64 * (1000.0 / 29.25) + 75.0 + (rng.next_f64() - 0.5) * 30.0;
            r.push(now, tick);
        }
        let est = r.ticks_per_ms(nominal) * 1000.0;
        assert!((est - 29.25).abs() < 0.05, "{est}");
    }

    #[test]
    fn rate_ignores_a_burst_of_late_states() {
        let mut r = rate();
        let tick_ms = 1000.0 / 30.0;
        let on_time = |tick: u64| tick as f64 * tick_ms;
        for tick in 0..300u64 {
            r.push(on_time(tick), tick);
        }
        // 2초 동안 아무것도 오지 않다가 그동안의 상태 60개가 거의 같은 시각에 옵니다.
        let burst_at = on_time(360);
        for tick in 300..360u64 {
            r.push(burst_at + (tick - 300) as f64 * 0.05, tick);
        }
        let nominal = 1.0 / tick_ms;
        let mut worst: f64 = 0.0;
        for tick in 361..660u64 {
            r.push(on_time(tick), tick);
            worst = worst.max((r.ticks_per_ms(nominal) / nominal - 1.0).abs());
        }
        assert!(
            worst < 0.005,
            "추정이 명목값에서 {:.2}% 벗어남",
            worst * 100.0
        );
    }

    #[test]
    fn playback_runs_behind_newest_and_glides() {
        let mut p = playback();
        let tick_ms = 1000.0 / 30.0;
        let delay = 3.0;
        let mut now = 0.0;
        for tick in 0..300u64 {
            now = tick as f64 * tick_ms + 75.0;
            p.on_state(tick, now);
            p.advance(now, tick_ms, 1.0 / tick_ms, delay, Some(tick));
            let t = p.tick().unwrap();
            assert!(
                t <= tick as f64 - delay + 1e-6,
                "최신 상태보다 지연만큼 뒤에 있어야 함"
            );
        }
        // 도착이 갑자기 빨라져도 한 프레임에 크게 뛰지 않음
        let before = p.tick().unwrap();
        p.on_state(300, now + 10.0);
        p.advance(now + 10.0, 10.0, 1.0 / tick_ms, delay, Some(300));
        let after = p.tick().unwrap();
        assert!(after - before <= 10.0 / tick_ms * 1.1 + 1e-9);
    }

    /// 30Hz 상태가 `every_ms`마다 `stall_ms` 동안 막혔다 한꺼번에 오는 연결을 60fps로 재생할 때, 재생 시각이 가장 새
    /// 상태를 앞질러 상대가 멈춰 있는 프레임의 비율
    fn starved_ratio(every_ms: f64, stall_ms: f64) -> f64 {
        let mut p = playback();
        let tick_ms = 1000.0 / 30.0;
        let rate = 1.0 / tick_ms;
        let arrive = |tick: u64| {
            let sent = tick as f64 * tick_ms + 75.0;
            let phase = sent % every_ms;
            if phase < stall_ms {
                sent - phase + stall_ms
            } else {
                sent
            }
        };
        let (mut next, mut newest, mut last) = (0u64, None, 0.0);
        let (mut frames, mut starved) = (0u32, 0u32);
        for frame in 0..(30 * 60) {
            let now = f64::from(frame) * 1000.0 / 60.0;
            while arrive(next) <= now {
                p.on_state(next, arrive(next));
                newest = Some(next);
                next += 1;
            }
            p.advance(now, now - last, rate, 3.0, newest);
            last = now;
            if now > 5000.0 {
                frames += 1;
                if let (Some(t), Some(n)) = (p.tick(), newest)
                    && t > n as f64
                {
                    starved += 1;
                }
            }
        }
        f64::from(starved) / f64::from(frames)
    }

    #[test]
    fn a_server_stall_does_not_drag_playback_back() {
        let mut p = playback();
        let tick_ms = 1000.0 / 30.0;
        let rate = 1.0 / tick_ms;
        let delay = 3.0;
        let arrive = |tick: u64| tick as f64 * tick_ms + 75.0;
        let mut last = 0.0;
        let mut step = |p: &mut Playback, now: f64, newest: u64| {
            p.advance(now, now - last, rate, delay, Some(newest));
            last = now;
            p.tick().unwrap()
        };
        for tick in 0..300u64 {
            p.on_state(tick, arrive(tick));
            step(&mut p, arrive(tick), tick);
        }
        // 서버가 0.5초(15틱) 멈췄다 풀리면 5틱만 몰아서 돌리고 나머지는 건너뜁니다. 서버 시간축으로는 늦은 상태 5개 뒤에
        // 제때 온 상태가 이어집니다.
        for tick in 300..305u64 {
            p.on_state(tick, arrive(315));
        }
        step(&mut p, arrive(315), 304);
        for tick in 316..420u64 {
            p.on_state(tick, arrive(tick));
            let t = step(&mut p, arrive(tick), tick);
            assert!(
                t >= tick as f64 - delay - 1.0,
                "{tick}틱을 받은 뒤 재생 시각 {t}"
            );
        }
    }

    #[test]
    fn short_stalls_are_smoothed_by_playing_later() {
        assert_eq!(starved_ratio(1000.0, 0.0), 0.0);
        let r = starved_ratio(1000.0, 150.0);
        assert!(r < 0.01, "멈춘 프레임 {:.2}%", r * 100.0);
    }

    #[test]
    fn playback_returns_to_the_present_right_after_a_burst() {
        let mut p = playback();
        let tick_ms = 1000.0 / 30.0;
        let rate = 1.0 / tick_ms;
        let delay = 3.0;
        let arrive = |tick: u64| tick as f64 * tick_ms + 75.0;
        let mut last = 0.0;
        let mut step = |p: &mut Playback, now: f64, newest: u64| {
            p.advance(now, now - last, rate, delay, Some(newest));
            last = now;
            p.tick().unwrap()
        };
        for tick in 0..300u64 {
            p.on_state(tick, arrive(tick));
            step(&mut p, arrive(tick), tick);
        }
        // 1초 막혔다 그동안의 상태 30개가 한꺼번에 온 뒤, 정상으로 이어집니다.
        for tick in 300..330u64 {
            p.on_state(tick, arrive(330));
        }
        for tick in 330..420u64 {
            p.on_state(tick, arrive(tick));
            let t = step(&mut p, arrive(tick), tick);
            assert!(
                t >= tick as f64 - delay - 1.0,
                "{tick}틱을 받은 뒤 재생 시각 {t}"
            );
        }
    }

    #[test]
    fn playback_stays_within_max_behind_after_a_burst() {
        let mut p = playback();
        let tick_ms = 1000.0 / 30.0;
        let rate = 1.0 / tick_ms;
        let delay = 3.0;
        let mut now = 0.0;
        for tick in 0..300u64 {
            now = tick as f64 * tick_ms + 75.0;
            p.on_state(tick, now);
            p.advance(now, tick_ms, rate, delay, Some(tick));
        }
        // 4초 동안 아무것도 오지 않다가 그동안의 상태 120개가 한꺼번에 도착합니다.
        let mut last = now;
        now += 4000.0;
        for tick in 300..420u64 {
            p.on_state(tick, now);
        }
        for frame in 0..120 {
            p.advance(now, now - last, rate, delay, Some(419));
            let t = p.tick().unwrap();
            assert!(t >= 419.0 - 63.0 - 1e-9, "{frame}번째 프레임 재생 시각 {t}");
            last = now;
            now += tick_ms;
        }
    }
}
