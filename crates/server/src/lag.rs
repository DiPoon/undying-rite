//! 연결별 지연 주입. 보내고 받는 메시지를 각각 지정한 만큼 늦춥니다.
//! `rtt_ms`는 왕복 지연이라 편도는 절반이고, 흔들림은 편도마다 ±jitter/2라서 왕복은 최대 ±jitter입니다.
//! WebSocket은 TCP 위라 순서가 바뀌지 않으므로, 앞 메시지보다 먼저 도착하지 않게 도착 시각을 앞 메시지 이후로 미룹니다.

use shared::rng::Rng;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use shared::protocol::{MAX_INJECTED_JITTER_MS, MAX_INJECTED_RTT_MS};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LagSpec {
    pub rtt_ms: u32,
    pub jitter_ms: u32,
}

impl LagSpec {
    /// 흔들림은 왕복 지연 이하로 자릅니다. 더 크면 편도 지연이 0 아래로 내려가 잘리므로, 실제로 넣는 지연의 평균과
    /// 폭이 "왕복 a ± b"라는 표시(환영 메시지로 알리는 값)와 달라집니다.
    pub fn new(rtt_ms: u32, jitter_ms: u32) -> Self {
        let rtt_ms = rtt_ms.min(MAX_INJECTED_RTT_MS);
        LagSpec {
            rtt_ms,
            jitter_ms: jitter_ms.min(MAX_INJECTED_JITTER_MS).min(rtt_ms),
        }
    }

    /// 연결이 주소로 요청한 지연. 서버 기본값보다 작게는 줄일 수 없습니다. 운영자가 `--lag-ms`로 모두에게 같은
    /// 지연을 준 시험에서 한 사람이 주소로 자기 지연만 없애지 못하게 하려는 것이고, 늘리는 것은 그 연결만 손해입니다.
    pub fn requested(default: LagSpec, rtt_ms: Option<u32>, jitter_ms: Option<u32>) -> Self {
        LagSpec::new(
            rtt_ms.map_or(default.rtt_ms, |v| v.max(default.rtt_ms)),
            jitter_ms.map_or(default.jitter_ms, |v| v.max(default.jitter_ms)),
        )
    }

    pub fn is_zero(&self) -> bool {
        self.rtt_ms == 0 && self.jitter_ms == 0
    }

    fn one_way(&self, rng: &mut Rng) -> Duration {
        let base = f64::from(self.rtt_ms) * 0.5;
        let jitter = f64::from(self.jitter_ms) * (rng.next_f64() - 0.5);
        Duration::from_secs_f64((base + jitter).max(0.0) / 1000.0)
    }
}

/// 넣은 순서대로, 각각 편도 지연만큼 늦게 내보내는 채널을 만듭니다. 지연이 0이면 바로 내보냅니다.
/// 들어오는 쪽, 지연 중인 것, 나가는 쪽이 각각 `capacity`개를 넘지 않습니다. 받는 쪽이 따라오지 못하면
/// 결국 들어오는 쪽이 차서 `try_send`가 실패하므로, 보내는 쪽이 그것을 보고 연결을 정리할 수 있습니다.
pub fn delay_line<T: Send + 'static>(
    lag: LagSpec,
    seed: u64,
    capacity: usize,
) -> (mpsc::Sender<T>, mpsc::Receiver<T>) {
    let cap = capacity.max(1);
    let (in_tx, mut in_rx) = mpsc::channel::<T>(cap);
    let (out_tx, out_rx) = mpsc::channel::<T>(cap);
    tokio::spawn(async move {
        let mut rng = Rng::new(seed, 2);
        let mut queue: VecDeque<(Instant, T)> = VecDeque::new();
        let mut last_due = Instant::now();
        let mut input_open = true;
        loop {
            if !input_open && queue.is_empty() {
                return;
            }
            let next_due = queue.front().map(|(d, _)| *d);
            // 지연 중인 것이 가득 차면 더 받지 않습니다. 그때는 맨 앞의 도착 시각이 있으므로 아래 분기가 살아 있습니다.
            tokio::select! {
                msg = in_rx.recv(), if input_open && queue.len() < cap => match msg {
                    Some(m) if lag.is_zero() => {
                        if out_tx.send(m).await.is_err() {
                            return;
                        }
                    }
                    Some(m) => {
                        let due = (Instant::now() + lag.one_way(&mut rng)).max(last_due);
                        last_due = due;
                        queue.push_back((due, m));
                    }
                    None => input_open = false,
                },
                () = sleep_until(next_due.unwrap_or_else(Instant::now)), if next_due.is_some() => {
                    let now = Instant::now();
                    while queue.front().is_some_and(|(d, _)| *d <= now) {
                        if let Some((_, m)) = queue.pop_front()
                            && out_tx.send(m).await.is_err()
                        {
                            return;
                        }
                    }
                }
            }
        }
    });
    (in_tx, out_rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_lag_cannot_go_below_server_default() {
        let none = LagSpec::default();
        assert_eq!(LagSpec::requested(none, None, None), none);
        assert_eq!(
            LagSpec::requested(none, Some(150), Some(30)),
            LagSpec::new(150, 30)
        );
        let server = LagSpec::new(150, 30);
        assert_eq!(LagSpec::requested(server, None, None), server);
        assert_eq!(LagSpec::requested(server, Some(0), Some(0)), server);
        assert_eq!(
            LagSpec::requested(server, Some(300), Some(10)),
            LagSpec::new(300, 30)
        );
        assert_eq!(
            LagSpec::requested(server, Some(u32::MAX), None).rtt_ms,
            MAX_INJECTED_RTT_MS
        );
        assert_eq!(
            LagSpec::new(0, 100),
            LagSpec::new(0, 0),
            "흔들림은 왕복 이하"
        );
        assert_eq!(LagSpec::new(40, 100).jitter_ms, 40);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_order_and_delays_within_bounds() {
        let lag = LagSpec::new(100, 60);
        let (tx, mut rx) = delay_line::<(u32, Instant)>(lag, 9, 64);
        tokio::spawn(async move {
            for i in 0..50u32 {
                tx.send((i, Instant::now())).await.unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let mut expect = 0;
        while let Some((i, sent)) = rx.recv().await {
            assert_eq!(i, expect, "순서가 유지되어야 함");
            let d = sent.elapsed().as_secs_f64() * 1000.0;
            assert!(d >= 19.0, "편도 최소 50-30=20ms 근처: {d}");
            assert!(d < 150.0, "편도 최대 80ms + 순서 대기: {d}");
            expect += 1;
        }
        assert_eq!(expect, 50);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_lag_passes_through() {
        let (tx, mut rx) = delay_line::<u8>(LagSpec::default(), 1, 4);
        tx.send(7).await.unwrap();
        assert_eq!(rx.recv().await, Some(7));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_receiver_eventually_fills_the_input() {
        // 받는 쪽이 읽지 않으면(소켓이 막힌 경우) 쌓이는 양에 상한이 있고, 보내는 쪽의 try_send가 실패합니다.
        for lag in [LagSpec::default(), LagSpec::new(20, 0)] {
            let cap = 8;
            let (tx, _rx) = delay_line::<u32>(lag, 3, cap);
            let mut accepted = 0;
            for i in 0..1000u32 {
                match tx.try_send(i) {
                    Ok(()) => accepted += 1,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if tx.try_send(i).is_err() {
                            break;
                        }
                        accepted += 1;
                    }
                }
            }
            assert!(accepted <= cap * 3 + 1, "{lag:?}: {accepted}개까지 받음");
        }
    }
}
