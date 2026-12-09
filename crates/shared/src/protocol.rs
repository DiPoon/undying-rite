//! 서버와 클라이언트가 주고받는 메시지 (architecture.md 6절).
//! 서버와 `client-core`가 같은 타입을 쓰고, 인코딩은 이 파일의 `encode`/`decode_*`에서만 합니다.

use crate::sim::{Character, CharacterInput, InputError, OtherCharacter, PlayerId};
use serde::{Deserialize, Serialize};
use std::fmt;

/// 메시지 형식이나 설정 항목이 바뀌면 올립니다. 환영 메시지는 설정 원문을 보내고 클라이언트는 모르는 항목을 거절하므로,
/// 설정 항목만 바뀌어도 옛 페이지는 입장한 뒤에야 실패합니다. 버전을 올리면 입장 단계에서 "새로고침해 주세요"로 거절됩니다.
/// 설정 항목이 바뀌었는데 올리지 않으면 `config.rs`의 `protocol_version_follows_config_schema` 시험이 실패합니다.
pub const PROTOCOL_VERSION: u32 = 6;

/// 연결별 지연 주입(시험용)의 상한. 서버는 주소의 값을 여기서 자르고, 설정 검증은 클라이언트의 미확인 입력
/// 보관 한도가 이 지연을 덮는지 확인합니다.
pub const MAX_INJECTED_RTT_MS: u32 = 2000;
pub const MAX_INJECTED_JITTER_MS: u32 = 1000;

pub const ROOM_CODE_MAX_CHARS: usize = 12;
pub const NAME_MAX_CHARS: usize = 16;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Join {
        protocol: u32,
        room: String,
        name: String,
    },
    Input {
        seq: u32,
        #[serde(flatten)]
        input: CharacterInput,
    },
    Ping {
        client_time: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome {
        protocol: u32,
        player_id: PlayerId,
        room: String,
        /// `config/balance.toml`의 원문. 클라이언트도 같은 파서로 읽어서 같은 틱 단위 값을 얻습니다.
        balance: String,
        /// 맵 텍스트 원문
        map: String,
        /// 서버가 이 연결에 실제로 넣는 지연(왕복 ms)과 흔들림(± ms). 주소의 값을 서버가 검증하고 자른 결과입니다.
        lag_ms: u32,
        jitter_ms: u32,
    },
    Rejected {
        reason: RejectReason,
    },
    Roster {
        players: Vec<RosterEntry>,
    },
    State {
        tick: u64,
        /// 서버가 밀려서 건너뛴 틱의 누적 수. `tick + skipped`가 실제 시간을 따라가는 서버 시간축입니다.
        /// 건너뛰는 동안 `tick`은 늘지 않으므로, 클라이언트가 `tick`만으로 서버 속도를 재면 계단이 생깁니다.
        skipped: u64,
        /// 서버가 마지막으로 처리한 이 플레이어의 입력 일련번호. 아직 없으면 0
        ack: u32,
        /// 서버가 이 플레이어의 입력을 모아 두려는 칸 수 (버퍼 목표 + 흔들림 때문에 늘린 칸). 클라이언트가 프레임이 밀렸을 때
        /// 만들 입력 수를 정하는 데 씁니다.
        input_target: u32,
        me: Option<Character>,
        others: Vec<OtherCharacter>,
    },
    Pong {
        client_time: f64,
        /// 응답을 보낸 순간의 서버 시간축 틱 (`tick + skipped`, 소수 부분 포함)
        server_tick: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum RejectReason {
    ProtocolMismatch { server: u32 },
    RoomFull,
    BadRoomCode,
    BadName,
    NotJoined,
    ServerError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterEntry {
    pub id: PlayerId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProtocolError {
    TooLarge { bytes: usize, max: usize },
    Malformed(String),
    BadInput(InputError),
    NotFinite,
    Encode(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolError::TooLarge { bytes, max } => {
                write!(f, "메시지가 너무 큽니다 ({bytes}바이트, 최대 {max})")
            }
            ProtocolError::Malformed(m) => write!(f, "메시지 형식이 틀렸습니다: {m}"),
            ProtocolError::BadInput(e) => write!(f, "입력 값이 틀렸습니다: {e:?}"),
            ProtocolError::NotFinite => write!(f, "유한하지 않은 숫자가 들어 있습니다"),
            ProtocolError::Encode(m) => write!(f, "메시지를 만들지 못했습니다: {m}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

pub fn encode<T: Serialize>(msg: &T) -> Result<String, ProtocolError> {
    serde_json::to_string(msg).map_err(|e| ProtocolError::Encode(e.to_string()))
}

/// 클라이언트가 보낸 메시지를 해석하고 값의 범위까지 검증합니다.
pub fn decode_client(text: &str, max_bytes: usize) -> Result<ClientMsg, ProtocolError> {
    if text.len() > max_bytes {
        return Err(ProtocolError::TooLarge {
            bytes: text.len(),
            max: max_bytes,
        });
    }
    let msg: ClientMsg =
        serde_json::from_str(text).map_err(|e| ProtocolError::Malformed(e.to_string()))?;
    match &msg {
        ClientMsg::Input { input, .. } => input.validate().map_err(ProtocolError::BadInput)?,
        ClientMsg::Ping { client_time } => {
            if !client_time.is_finite() {
                return Err(ProtocolError::NotFinite);
            }
        }
        ClientMsg::Join { .. } => {}
    }
    Ok(msg)
}

/// 서버가 보낸 메시지를 해석합니다. 서버도 믿을 수 있는 쪽이지만, 클라이언트가 패닉하지 않게 숫자는 검사합니다.
pub fn decode_server(text: &str) -> Result<ServerMsg, ProtocolError> {
    let msg: ServerMsg =
        serde_json::from_str(text).map_err(|e| ProtocolError::Malformed(e.to_string()))?;
    let finite = match &msg {
        ServerMsg::State { me, others, .. } => {
            me.as_ref().is_none_or(Character::is_finite)
                && others
                    .iter()
                    .all(|o| o.pos.is_finite() && o.facing.is_finite())
        }
        ServerMsg::Pong {
            client_time,
            server_tick,
        } => client_time.is_finite() && server_tick.is_finite(),
        _ => true,
    };
    if finite {
        Ok(msg)
    } else {
        Err(ProtocolError::NotFinite)
    }
}

/// 방 코드는 영문자와 숫자 1~12자이고 대문자로 맞춥니다.
pub fn normalize_room_code(raw: &str) -> Option<String> {
    let code = raw.trim();
    let ok = !code.is_empty()
        && code.chars().count() <= ROOM_CODE_MAX_CHARS
        && code.chars().all(|c| c.is_ascii_alphanumeric());
    ok.then(|| code.to_ascii_uppercase())
}

/// 이름은 앞뒤 공백을 뺀 1~16자입니다. 제어 문자, 보통 공백(U+0020)이 아닌 공백(줄 구분자, 폭 없는 공백 등),
/// 아무것도 그리지 않는 문자를 넣을 수 없고, 결합 부호나 변이 선택자가 아닌 보이는 글자가 하나 이상 있어야 합니다.
/// 이런 문자를 허용하면 한글 채움 문자만으로 빈 이름을 만들거나, 방향 덮어쓰기로 다른 사람 이름처럼 보이게 꾸밀 수 있습니다.
pub fn normalize_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let ok = name.chars().count() <= NAME_MAX_CHARS
        && !name
            .chars()
            .any(|c| c.is_control() || (c.is_whitespace() && c != ' ') || is_hidden(c))
        && name.chars().any(|c| c != ' ' && !is_modifier(c));
    ok.then(|| name.to_string())
}

/// 그리지 않는 문자. 유니코드가 정한 기본 무시 문자(DerivedCoreProperties.txt의 Default_Ignorable_Code_Point,
/// 15.1 기준)를 그대로 옮겨서, 빠진 문자를 하나씩 더하지 않아도 되게 했습니다. 그중 변이 선택자(U+FE00~FE0F,
/// U+E0100~E01EF)는 이모지(❤️)에 쓰이므로 빼서 `is_modifier`로 다룹니다. 표준 라이브러리에 이 속성이 없어 범위를 직접 둡니다.
fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFF8}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E00FF}'
            | '\u{E01F0}'..='\u{E0FFF}'
    ) || is_blank_symbol(c)
}

/// 기본 무시 문자는 아니지만 빈칸으로 그려지는 문자(점자 빈칸, 주석용 서식 문자).
fn is_blank_symbol(c: char) -> bool {
    matches!(c, '\u{2800}' | '\u{FFF9}'..='\u{FFFB}')
}

/// 앞 글자의 모양만 바꾸는 문자(결합 부호, 변이 선택자). 이름에 쓸 수는 있지만 이것만으로는 보이는 글자가 아닙니다.
fn is_modifier(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::Vec2;

    #[test]
    fn input_round_trip_is_flat_and_exact() {
        let msg = ClientMsg::Input {
            seq: 7,
            input: CharacterInput {
                move_x: -1,
                move_y: 1,
                aim: 0.1 + 0.2,
            },
        };
        let text = encode(&msg).unwrap();
        assert_eq!(
            text,
            r#"{"type":"input","seq":7,"move_x":-1,"move_y":1,"aim":0.30000000000000004}"#
        );
        assert_eq!(decode_client(&text, 2048).unwrap(), msg);
    }

    #[test]
    fn state_round_trip_keeps_every_bit() {
        let me = Character {
            id: PlayerId(3),
            pos: Vec2::new(12.345_678_901_234_567, 1.0 / 3.0),
            vel: Vec2::new(-0.133_333_333_333_333_33, 1e-17),
            facing: std::f64::consts::FRAC_PI_4,
        };
        let msg = ServerMsg::State {
            tick: 99,
            skipped: 0,
            ack: 5,
            input_target: 3,
            me: Some(me.clone()),
            others: vec![],
        };
        match decode_server(&encode(&msg).unwrap()).unwrap() {
            ServerMsg::State { me: Some(got), .. } => {
                assert_eq!(got.pos.x.to_bits(), me.pos.x.to_bits());
                assert_eq!(got.pos.y.to_bits(), me.pos.y.to_bits());
                assert_eq!(got.vel.x.to_bits(), me.vel.x.to_bits());
                assert_eq!(got.vel.y.to_bits(), me.vel.y.to_bits());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn bad_client_messages_are_errors_not_panics() {
        let cases = [
            r#"{"type":"input","seq":1,"move_x":2,"move_y":0,"aim":0}"#,
            r#"{"type":"input","seq":1,"move_x":300,"move_y":0,"aim":0}"#,
            r#"{"type":"input","seq":1,"move_x":0,"move_y":0,"aim":1e999}"#,
            r#"{"type":"input","seq":-1,"move_x":0,"move_y":0,"aim":0}"#,
            r#"{"type":"teleport","x":1}"#,
            r#"{"type":"ping"}"#,
            "not json",
            "",
        ];
        for c in cases {
            assert!(decode_client(c, 2048).is_err(), "{c}");
        }
        let big = format!(
            r#"{{"type":"join","protocol":1,"room":"A","name":"{}"}}"#,
            "x".repeat(4000)
        );
        assert!(matches!(
            decode_client(&big, 2048),
            Err(ProtocolError::TooLarge { .. })
        ));
    }

    #[test]
    fn room_code_and_name_rules() {
        assert_eq!(normalize_room_code(" ab12 ").as_deref(), Some("AB12"));
        assert_eq!(normalize_room_code(""), None);
        assert_eq!(normalize_room_code("방"), None);
        assert_eq!(normalize_room_code("ABCDEFGHIJKLM"), None);
        assert_eq!(normalize_name("  민수 ").as_deref(), Some("민수"));
        assert_eq!(normalize_name("a\u{0007}b"), None);
        assert_eq!(normalize_name(&"가".repeat(17)), None);
        assert_eq!(
            normalize_name("\u{200B}\u{200B}"),
            None,
            "폭 없는 공백만으로 된 이름"
        );
        assert_eq!(normalize_name("a\u{202E}b"), None, "방향 덮어쓰기");
        assert_eq!(normalize_name("\u{FEFF}민수"), None);
        assert_eq!(normalize_name(""), None);
        for blank in ["\u{3164}", "\u{FFA0}", "\u{115F}\u{1160}", "\u{2800}"] {
            assert_eq!(normalize_name(blank), None, "{blank:?}");
        }
        assert_eq!(
            normalize_name("\u{3164}민수"),
            None,
            "한글 채움 문자로 앞을 비움"
        );
        assert_eq!(normalize_name("\u{E0041}"), None, "태그 문자");
        assert_eq!(
            normalize_name("a\u{E0041}\u{E0042}"),
            None,
            "태그 문자로 숨긴 글"
        );
        for hidden in ["\u{180B}", "\u{180F}", "\u{17B4}", "\u{034F}", "\u{1D173}"] {
            assert_eq!(normalize_name(hidden), None, "{hidden:?}");
        }
        assert_eq!(normalize_name("a\u{2028}b"), None, "줄 구분자");
        assert_eq!(normalize_name("a\u{00A0}b"), None, "보통 공백이 아닌 공백");
        assert_eq!(normalize_name("민 수").as_deref(), Some("민 수"));
        assert_eq!(normalize_name("\u{FE0F}"), None, "변이 선택자만");
        assert_eq!(normalize_name("\u{0301}\u{0301}"), None, "결합 부호만");
        assert_eq!(normalize_name("e\u{0301}").as_deref(), Some("e\u{0301}"));
        assert_eq!(
            normalize_name("\u{2764}\u{FE0F}").as_deref(),
            Some("\u{2764}\u{FE0F}")
        );
    }
}
