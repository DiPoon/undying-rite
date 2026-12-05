//! 개발 도구 (저장소 루트에서 실행)
//!   tools soak [--clients 4] [--lag-ms 150] [--jitter-ms 30] [--secs 60]
//!   tools determinism [--seed 20261127] [--ticks 3000]
//!   tools clients --url ws://127.0.0.1:8080/ws --room ABC [--clients 2] [--secs 600]

mod soak;
mod testclient;

use server::lag::LagSpec;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use testclient::{Pattern, run_client};

const USAGE: &str = "\
사용법 (저장소 루트에서):
  tools soak [--clients 4] [--lag-ms 150] [--jitter-ms 30] [--secs 60]
      서버를 이 프로세스 안에 띄우고 테스트 클라이언트로 M0 자동 확인을 합니다. 실패하면 종료 코드 1.
  tools determinism [--seed 20261127] [--ticks 3000]
      정해진 입력열을 돌려 상태 해시를 출력합니다. WebAssembly 빌드의 결과와 비교하는 데 씁니다.
  tools clients --url ws://127.0.0.1:8080/ws --room 방코드 [--clients 2] [--secs 600] [--lag-ms 0] [--jitter-ms 0]
      이미 떠 있는 서버의 방에 무작위로 움직이는 테스트 클라이언트를 넣습니다. 끝나면 예측 오차를 출력합니다.
soak, determinism 공통: [--config config/balance.toml] [--map maps/test.txt]
  (clients는 서버가 보내 주는 설정과 맵을 씁니다)";

struct Args(HashMap<String, String>);

/// `--secs`의 상한 (하루). 시간 값으로 바꿀 수 있는 범위 안에 두려는 안전 상한입니다.
const MAX_SECS: f64 = 86_400.0;

/// 명령마다 받는 옵션 (앞의 `--` 없이)
fn options_of(cmd: &str) -> Result<&'static [&'static str], String> {
    match cmd {
        "soak" => Ok(&["clients", "lag-ms", "jitter-ms", "secs", "config", "map"]),
        "determinism" => Ok(&["seed", "ticks", "config", "map"]),
        "clients" => Ok(&["url", "room", "clients", "secs", "lag-ms", "jitter-ms"]),
        other => Err(format!("모르는 명령 {other}")),
    }
}

impl Args {
    /// 도움말을 요청하면 `Ok(None)`. 옵션 이름을 먼저 확인해서, 모르는 옵션이나 오타를 값이 없다는 오류로
    /// 잘못 알리거나 조용히 무시하지 않습니다.
    fn parse(rest: &[String], known: &[&str]) -> Result<Option<Args>, String> {
        let mut map = HashMap::new();
        let mut it = rest.iter();
        while let Some(k) = it.next() {
            if k == "--help" || k == "-h" {
                return Ok(None);
            }
            let key = k
                .strip_prefix("--")
                .filter(|key| known.contains(key))
                .ok_or_else(|| format!("모르는 옵션 {k}"))?;
            let v = it.next().ok_or_else(|| format!("{k}에 값이 없습니다"))?;
            map.insert(key.to_string(), v.clone());
        }
        Ok(Some(Args(map)))
    }

    fn str(&self, k: &str, default: &str) -> String {
        self.0
            .get(k)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    /// 테스트 클라이언트 수. 0이면 아무것도 돌리지 않고 성공으로 끝나므로 거절합니다.
    fn clients(&self, default: usize) -> Result<usize, String> {
        match self.num("clients", default)? {
            0 => Err("--clients는 1 이상이어야 합니다".into()),
            n => Ok(n),
        }
    }

    /// 실행 시간 (초). 무한대, NaN, 0 이하는 시간 값으로 바꿀 때 패닉하므로 여기서 거릅니다.
    fn secs(&self, default: f64) -> Result<f64, String> {
        let v: f64 = self.num("secs", default)?;
        if v.is_finite() && v > 0.0 && v <= MAX_SECS {
            Ok(v)
        } else {
            Err(format!(
                "--secs는 0보다 크고 {MAX_SECS} 이하인 초여야 합니다: {v}"
            ))
        }
    }

    fn num<T: std::str::FromStr>(&self, k: &str, default: T) -> Result<T, String> {
        match self.0.get(k) {
            None => Ok(default),
            Some(v) => v
                .parse()
                .map_err(|_| format!("--{k}의 값 {v}를 읽지 못했습니다")),
        }
    }
}

fn run() -> Result<bool, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = argv.first() else {
        return Err(String::new());
    };
    let Some(args) = Args::parse(&argv[1..], options_of(cmd)?)? else {
        println!("{USAGE}");
        return Ok(true);
    };
    let config_path = PathBuf::from(args.str("config", "config/balance.toml"));
    let map_path = PathBuf::from(args.str("map", "maps/test.txt"));
    match cmd.as_str() {
        "soak" => soak::run(soak::SoakOptions {
            clients: args.clients(4)?,
            lag: LagSpec::new(args.num("lag-ms", 150)?, args.num("jitter-ms", 30)?),
            secs: args.secs(60.0)?,
            config_path,
            map_path,
        }),
        "determinism" => {
            let balance = std::fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
            let map = std::fs::read_to_string(&map_path).map_err(|e| e.to_string())?;
            let seed: u32 = args.num("seed", 20_261_127)?;
            let ticks: u32 = args.num("ticks", 3000)?;
            let r = shared::scenario::run(&balance, &map, u64::from(seed), ticks)?;
            println!("{}", r.to_line());
            Ok(true)
        }
        "clients" => {
            let url = args.0.get("url").cloned().ok_or("--url이 필요합니다")?;
            let room = args.0.get("room").cloned().ok_or("--room이 필요합니다")?;
            let clients = args.clients(2)?;
            let secs = args.secs(600.0)?;
            // 옵션을 준 것만 붙입니다. 붙이지 않으면 서버의 --lag-ms, --jitter-ms 기본값이 적용됩니다.
            let mut query = Vec::new();
            if args.0.contains_key("lag-ms") {
                query.push(format!("lag_ms={}", args.num::<u32>("lag-ms", 0)?));
            }
            if args.0.contains_key("jitter-ms") {
                query.push(format!("jitter_ms={}", args.num::<u32>("jitter-ms", 0)?));
            }
            let url = if query.is_empty() {
                url
            } else {
                let sep = if url.contains('?') { '&' } else { '?' };
                format!("{url}{sep}{}", query.join("&"))
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let outcomes = rt.block_on(async {
                let tasks: Vec<_> = (0..clients)
                    .map(|i| {
                        tokio::spawn(run_client(
                            url.clone(),
                            room.clone(),
                            format!("시험{}", i + 1),
                            secs,
                            Pattern::RandomWalk {
                                seed: 100 + i as u64,
                            },
                            1.0,
                        ))
                    })
                    .collect();
                let mut out = Vec::new();
                let mut panics = Vec::new();
                for t in tasks {
                    match t.await {
                        Ok(o) => out.push(o),
                        Err(e) => panics.push(e.to_string()),
                    }
                }
                (out, panics)
            });
            let (outcomes, panics) = outcomes;
            for p in &panics {
                println!("클라이언트 태스크 실패: {p}");
            }
            for o in &outcomes {
                let p = &o.report.prediction;
                println!(
                    "{}: 상태 {}개, 최대 예측 오차 {:.4}cm, 즉시 맞춤 {}, 끊김 {}",
                    o.name,
                    o.report.states_received,
                    p.max_error_m * 100.0,
                    p.snaps,
                    o.disconnected.as_deref().unwrap_or("없음")
                );
            }
            Ok(panics.is_empty()
                && outcomes.len() == clients
                && outcomes.iter().all(|o| o.disconnected.is_none()))
        }
        other => Err(format!("모르는 명령 {other}")),
    }
}

fn main() -> ExitCode {
    let first = std::env::args().nth(1);
    if matches!(first.as_deref(), Some("--help" | "-h" | "help")) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{e}\n");
            }
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(cmd: &str, args: &[&str]) -> Result<Option<Vec<String>>, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        Args::parse(&args, options_of(cmd)?).map(|a| {
            a.map(|a| {
                let mut keys: Vec<String> = a.0.into_keys().collect();
                keys.sort();
                keys
            })
        })
    }

    #[test]
    fn options_are_checked_before_their_values() {
        assert_eq!(
            parse("soak", &["--clients", "4", "--secs", "10"]),
            Ok(Some(vec!["clients".into(), "secs".into()]))
        );
        assert_eq!(parse("soak", &["--help"]), Ok(None));
        assert_eq!(parse("soak", &["--clients", "4", "-h"]), Ok(None));
        assert_eq!(
            parse("soak", &["--verbose"]),
            Err("모르는 옵션 --verbose".into())
        );
        assert_eq!(
            parse("soak", &["--clinets", "4"]),
            Err("모르는 옵션 --clinets".into())
        );
        assert_eq!(
            parse("soak", &["--url", "ws://x"]),
            Err("모르는 옵션 --url".into())
        );
        assert_eq!(
            parse("soak", &["--secs"]),
            Err("--secs에 값이 없습니다".into())
        );
        assert_eq!(parse("bots", &[]), Err("모르는 명령 bots".into()));
        assert_eq!(
            parse("clients", &["--map", "maps/test.txt"]),
            Err("모르는 옵션 --map".into())
        );
    }

    #[test]
    fn clients_must_be_at_least_one() {
        let clients = |v: &str| {
            let args = vec!["--clients".to_string(), v.to_string()];
            Args::parse(&args, options_of("clients")?)?
                .ok_or_else(String::new)?
                .clients(2)
        };
        assert_eq!(clients("3"), Ok(3));
        assert!(clients("0").is_err());
    }

    #[test]
    fn secs_must_be_a_finite_positive_number() {
        let secs = |v: &str| {
            let args = vec!["--secs".to_string(), v.to_string()];
            Args::parse(&args, options_of("soak")?)?
                .ok_or_else(String::new)?
                .secs(60.0)
        };
        assert_eq!(secs("10"), Ok(10.0));
        for bad in ["inf", "NaN", "-1", "0", "1e300"] {
            assert!(secs(bad).is_err(), "{bad}");
        }
    }
}
