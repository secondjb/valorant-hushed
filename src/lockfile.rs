use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use reqwest::blocking::Client;
use serde_json::Value;
use windows::core::PWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use crate::config::AppConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockfileInfo {
    pub name: String,
    pub pid: u32,
    pub port: u16,
    pub password: String,
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceInfo {
    pub session_loop_state: String,
    pub queue_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateStatus {
    Inactive,
    UnfocusedHold { queue_id: String },
    Active { queue_id: String },
}

pub trait LockfileGate: Send {
    fn poll(&mut self, cfg: &AppConfig) -> GateStatus;
}

pub fn default_lockfile_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Riot Games")
        .join("Riot Client")
        .join("Config")
        .join("lockfile")
}

pub fn parse_lockfile(raw: &str) -> Option<LockfileInfo> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split(':');
    let name = parts.next()?.trim();
    let pid_str = parts.next()?.trim();
    let port_str = parts.next()?.trim();
    let password = parts.next()?.trim();
    let protocol = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }
    if name.is_empty() || password.is_empty() || protocol.is_empty() {
        return None;
    }
    let pid: u32 = pid_str.parse().ok()?;
    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some(LockfileInfo {
        name: name.to_string(),
        pid,
        port,
        password: password.to_string(),
        protocol: protocol.to_string(),
    })
}

pub fn parse_valorant_presence(presences_json: &Value, my_puuid: &str) -> Option<PresenceInfo> {
    let presences = presences_json.get("presences")?.as_array()?;
    let entry = presences.iter().find(|item| {
        item.get("puuid").and_then(Value::as_str) == Some(my_puuid)
            && item
                .get("product")
                .and_then(Value::as_str)
                .is_some_and(|p| p.eq_ignore_ascii_case("valorant"))
    })?;

    let private_b64 = entry.get("private").and_then(Value::as_str)?;
    if private_b64.is_empty() {
        return None;
    }
    let decoded = STANDARD.decode(private_b64).ok()?;
    let private_json: Value = serde_json::from_slice(&decoded).ok()?;

    let session_loop_state = private_json
        .get("sessionLoopState")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            private_json
                .get("matchPresenceData")
                .and_then(|m| m.get("sessionLoopState"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            private_json
                .get("partyPresenceData")
                .and_then(|p| p.get("partyOwnerSessionLoopState"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?
        .to_string();

    let mut queue_id = private_json
        .get("queueId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            private_json
                .get("matchPresenceData")
                .and_then(|m| m.get("queueId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();

    if queue_id.is_empty() {
        let provisioning_flow = private_json
            .get("provisioningFlow")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                private_json
                    .get("matchPresenceData")
                    .and_then(|m| m.get("provisioningFlow"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                private_json
                    .get("partyPresenceData")
                    .and_then(|p| p.get("partyOwnerProvisioningFlow"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        if provisioning_flow.is_some_and(|f| f.eq_ignore_ascii_case("CustomGame")) {
            queue_id = "custom".to_string();
        }
    }

    Some(PresenceInfo {
        session_loop_state,
        queue_id,
    })
}

pub fn evaluate_gate(
    presence: Option<&PresenceInfo>,
    is_focused: bool,
    cfg: &AppConfig,
) -> GateStatus {
    let Some(presence) = presence else {
        return GateStatus::Inactive;
    };
    if !presence.session_loop_state.eq_ignore_ascii_case("INGAME") {
        return GateStatus::Inactive;
    }
    if !cfg.is_queue_allowed(&presence.queue_id) {
        return GateStatus::Inactive;
    }
    if cfg.only_when_focused && !is_focused {
        return GateStatus::UnfocusedHold {
            queue_id: presence.queue_id.clone(),
        };
    }
    GateStatus::Active {
        queue_id: presence.queue_id.clone(),
    }
}

pub fn is_valorant_foreground() -> bool {
    // SAFETY: All Win32 pointers/buffers are valid and scoped to this call, and OpenProcess handle is always closed.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("VALORANT-Win64-Shipping.exe"))
    }
}

pub struct RiotLockfileGate {
    lockfile_path: PathBuf,
    client: Option<Client>,
}

impl Default for RiotLockfileGate {
    fn default() -> Self {
        Self::new(default_lockfile_path())
    }
}

impl RiotLockfileGate {
    pub fn new(lockfile_path: PathBuf) -> Self {
        Self {
            lockfile_path,
            client: None,
        }
    }

    fn ensure_client(&mut self) -> Option<&Client> {
        if self.client.is_none() {
            let client = Client::builder()
                .danger_accept_invalid_certs(true)
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .ok()?;
            self.client = Some(client);
        }
        self.client.as_ref()
    }

    fn fetch_presence(&mut self, info: &LockfileInfo) -> Option<PresenceInfo> {
        let client = self.ensure_client()?;

        let session_url = format!("https://127.0.0.1:{}/chat/v1/session", info.port);
        let session_json: Value = client
            .get(session_url)
            .basic_auth("riot", Some(&info.password))
            .send()
            .ok()?
            .json()
            .ok()?;
        let my_puuid = session_json.get("puuid").and_then(Value::as_str)?;

        let presences_url = format!("https://127.0.0.1:{}/chat/v4/presences", info.port);
        let presences_json: Value = client
            .get(presences_url)
            .basic_auth("riot", Some(&info.password))
            .send()
            .ok()?
            .json()
            .ok()?;

        parse_valorant_presence(&presences_json, my_puuid)
    }
}

impl LockfileGate for RiotLockfileGate {
    fn poll(&mut self, cfg: &AppConfig) -> GateStatus {
        let raw = match fs::read_to_string(&self.lockfile_path) {
            Ok(raw) => raw,
            Err(_) => {
                self.client = None;
                return GateStatus::Inactive;
            }
        };
        let Some(info) = parse_lockfile(&raw) else {
            self.client = None;
            return GateStatus::Inactive;
        };

        let Some(presence) = self.fetch_presence(&info) else {
            self.client = None;
            return GateStatus::Inactive;
        };

        let in_allowed_game = presence.session_loop_state.eq_ignore_ascii_case("INGAME")
            && cfg.is_queue_allowed(&presence.queue_id);
        let is_focused = if cfg.only_when_focused && in_allowed_game {
            is_valorant_foreground()
        } else {
            true
        };

        evaluate_gate(Some(&presence), is_focused, cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_lockfile_valid_and_malformed() {
        let valid = parse_lockfile("Riot Client:12345:54321:secret-pass:https\n")
            .expect("valid lockfile should parse");
        assert_eq!(
            valid,
            LockfileInfo {
                name: "Riot Client".to_string(),
                pid: 12345,
                port: 54321,
                password: "secret-pass".to_string(),
                protocol: "https".to_string(),
            }
        );

        assert!(parse_lockfile("").is_none());
        assert!(parse_lockfile("Riot Client:123:54321").is_none());
        assert!(parse_lockfile("Riot Client:123:notaport:pass:https").is_none());
        assert!(parse_lockfile("Riot Client:123:0:pass:https").is_none());
        assert!(parse_lockfile("Riot Client:notapid:54321:pass:https").is_none());
        assert!(parse_lockfile("Riot Client:123:54321::https").is_none());
        assert!(parse_lockfile("Riot Client:123:54321:pass:https:extra").is_none());
    }

    #[test]
    fn parse_valorant_presence_decodes_base64_private_json() {
        let private_payload = json!({
            "sessionLoopState": "INGAME",
            "queueId": "competitive"
        });
        let encoded = STANDARD.encode(private_payload.to_string());

        let presences = json!({
            "presences": [
                {
                    "puuid": "other-player",
                    "product": "valorant",
                    "private": STANDARD.encode(json!({"sessionLoopState": "MENUS", "queueId": ""}).to_string())
                },
                {
                    "puuid": "my-puuid",
                    "product": "league_of_legends",
                    "private": encoded
                },
                {
                    "puuid": "my-puuid",
                    "product": "valorant",
                    "private": encoded
                }
            ]
        });

        let parsed = parse_valorant_presence(&presences, "my-puuid")
            .expect("matching valorant presence should decode");
        assert_eq!(
            parsed,
            PresenceInfo {
                session_loop_state: "INGAME".to_string(),
                queue_id: "competitive".to_string(),
            }
        );

        // Missing queueId yields empty string.
        let no_queue_encoded = STANDARD.encode(json!({"sessionLoopState": "INGAME"}).to_string());
        let no_queue_presences = json!({
            "presences": [
                {
                    "puuid": "my-puuid",
                    "product": "valorant",
                    "private": no_queue_encoded
                }
            ]
        });
        let parsed_no_queue = parse_valorant_presence(&no_queue_presences, "my-puuid")
            .expect("presence without queueId should still decode");
        assert_eq!(parsed_no_queue.session_loop_state, "INGAME");
        assert_eq!(parsed_no_queue.queue_id, "");

        assert!(parse_valorant_presence(&presences, "missing-puuid").is_none());

        // Newer Riot Client presence nests both sessionLoopState and queueId under matchPresenceData.
        let nested_payload = json!({
            "isIdle": false,
            "isValid": true,
            "matchPresenceData": {
                "gameScoreType": "Rounds",
                "matchMap": "/Game/Maps/Triad/Triad",
                "provisioningFlow": "Matchmaking",
                "queueId": "swiftplay",
                "sessionLoopState": "INGAME"
            }
        });
        let nested_presences = json!({
            "presences": [
                {
                    "puuid": "my-puuid",
                    "product": "valorant",
                    "private": STANDARD.encode(nested_payload.to_string())
                }
            ]
        });
        let parsed_nested = parse_valorant_presence(&nested_presences, "my-puuid")
            .expect("nested matchPresenceData should decode");
        assert_eq!(
            parsed_nested,
            PresenceInfo {
                session_loop_state: "INGAME".to_string(),
                queue_id: "swiftplay".to_string(),
            }
        );

        // Custom games send an empty queueId with provisioningFlow = "CustomGame".
        let custom_payload = json!({
            "isIdle": false,
            "isValid": true,
            "matchPresenceData": {
                "gameScoreType": "Rounds",
                "matchMap": "/Game/Maps/Jam/Jam",
                "provisioningFlow": "CustomGame",
                "queueId": "",
                "sessionLoopState": "INGAME"
            },
            "partyPresenceData": {
                "partyOwnerProvisioningFlow": "CustomGame",
                "partyOwnerSessionLoopState": "INGAME",
                "partyState": "CUSTOM_GAME_SETUP"
            }
        });
        let custom_presences = json!({
            "presences": [
                {
                    "puuid": "my-puuid",
                    "product": "valorant",
                    "private": STANDARD.encode(custom_payload.to_string())
                }
            ]
        });
        let parsed_custom = parse_valorant_presence(&custom_presences, "my-puuid")
            .expect("custom game presence should decode");
        assert_eq!(
            parsed_custom,
            PresenceInfo {
                session_loop_state: "INGAME".to_string(),
                queue_id: "custom".to_string(),
            }
        );
    }

    #[test]
    fn evaluate_gate_handles_3_states_and_queue_filter() {
        let cfg = AppConfig::default();

        let comp = PresenceInfo {
            session_loop_state: "INGAME".to_string(),
            queue_id: "competitive".to_string(),
        };
        assert_eq!(
            evaluate_gate(Some(&comp), true, &cfg),
            GateStatus::Active {
                queue_id: "competitive".to_string()
            }
        );
        assert_eq!(
            evaluate_gate(Some(&comp), false, &cfg),
            GateStatus::UnfocusedHold {
                queue_id: "competitive".to_string()
            }
        );

        let mut ignore_focus = cfg.clone();
        ignore_focus.only_when_focused = false;
        assert_eq!(
            evaluate_gate(Some(&comp), false, &ignore_focus),
            GateStatus::Active {
                queue_id: "competitive".to_string()
            }
        );

        for blocked_queue in ["hurm", "deathmatch", ""] {
            let p = PresenceInfo {
                session_loop_state: "INGAME".to_string(),
                queue_id: blocked_queue.to_string(),
            };
            assert_eq!(
                evaluate_gate(Some(&p), true, &cfg),
                GateStatus::Inactive,
                "queue {blocked_queue:?} should be inactive"
            );
        }

        for non_game_state in ["MENUS", "PREGAME"] {
            let p = PresenceInfo {
                session_loop_state: non_game_state.to_string(),
                queue_id: "competitive".to_string(),
            };
            assert_eq!(
                evaluate_gate(Some(&p), true, &cfg),
                GateStatus::Inactive,
                "state {non_game_state:?} should be inactive"
            );
        }

        assert_eq!(evaluate_gate(None, true, &cfg), GateStatus::Inactive);
    }
}
