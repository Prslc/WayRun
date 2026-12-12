use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::wire::{Action, SessionVerb};

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct UsageKey(pub(super) String);

// Freeze v3's JSON spelling and field order. Borrow on the ranking path and
// deserialize owned values only when importing old keys.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum StoredAction<S, P> {
    Run {
        cmd: S,
    },
    RunInTerminal {
        cmd: S,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_open: bool,
    },
    Session {
        verb: S,
    },
    Launch {
        desktop_id: S,
    },
    DesktopAction {
        desktop_id: S,
        action_id: S,
    },
    Reveal {
        uri: S,
    },
    Terminal {
        uri: S,
    },
    Open {
        uri: S,
    },
    OpenWith {
        desktop_id: S,
        uri: S,
    },
    Plugin {
        plugin: S,
        action: S,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<P>,
    },
}

impl UsageKey {
    pub(crate) fn for_action(action: &Action) -> Option<Self> {
        let stored: StoredAction<&str, &Value> = match action {
            Action::Copy { .. } => return None,
            Action::Run { cmd } => StoredAction::Run { cmd },
            Action::RunInTerminal { cmd, keep_open } => StoredAction::RunInTerminal {
                cmd,
                keep_open: *keep_open,
            },
            Action::Session { verb } => StoredAction::Session {
                verb: match verb {
                    SessionVerb::Lock => "lock",
                    SessionVerb::Suspend => "suspend",
                    SessionVerb::Reboot => "reboot",
                    SessionVerb::Shutdown => "shutdown",
                    SessionVerb::Logout => "logout",
                },
            },
            Action::Launch { desktop_id } => StoredAction::Launch { desktop_id },
            Action::DesktopAction {
                desktop_id,
                action_id,
            } => StoredAction::DesktopAction {
                desktop_id,
                action_id,
            },
            Action::Reveal { uri } => StoredAction::Reveal { uri },
            Action::Terminal { uri } => StoredAction::Terminal { uri },
            Action::Open { uri } => StoredAction::Open { uri },
            Action::OpenWith { desktop_id, uri } => StoredAction::OpenWith { desktop_id, uri },
            Action::Plugin {
                plugin,
                action,
                payload,
            } => StoredAction::Plugin {
                plugin,
                action,
                payload: payload.as_ref(),
            },
        };
        serde_json::to_string(&stored).ok().map(Self)
    }

    pub(in crate::system::db) fn from_legacy(key: &str) -> Option<Self> {
        if key.starts_with('{') {
            let stored: StoredAction<String, Value> = serde_json::from_str(key).ok()?;
            return serde_json::to_string(&stored).ok().map(Self);
        }
        let (scheme, value) = key.split_once(':')?;
        let stored: StoredAction<&str, &Value> = match scheme {
            "run" => StoredAction::Run { cmd: value },
            "launch" => StoredAction::Launch { desktop_id: value },
            "action" => {
                let (desktop_id, action_id) = value.split_once(':')?;
                StoredAction::DesktopAction {
                    desktop_id,
                    action_id,
                }
            }
            "http" | "https" | "file" => StoredAction::Open { uri: key },
            _ => return None,
        };
        serde_json::to_string(&stored).ok().map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_and_import_match_stored_v3_keys() {
        for raw in [
            r#"{"type":"run","cmd":"x"}"#,
            r#"{"type":"run_in_terminal","cmd":"x"}"#,
            r#"{"type":"run_in_terminal","cmd":"x","keep_open":true}"#,
            r#"{"type":"launch","desktop_id":"x"}"#,
            r#"{"type":"session","verb":"reboot"}"#,
            r#"{"type":"desktop_action","desktop_id":"x","action_id":"y"}"#,
            r#"{"type":"reveal","uri":"file:///x"}"#,
            r#"{"type":"terminal","uri":"file:///x"}"#,
            r#"{"type":"open","uri":"file:///x"}"#,
            r#"{"type":"open_with","desktop_id":"x","uri":"file:///x"}"#,
            r#"{"type":"plugin","plugin":"p","action":"x"}"#,
            r#"{"type":"plugin","plugin":"p","action":"x","payload":{"a":[1,2]}}"#,
        ] {
            let action: Action = serde_json::from_str(raw).unwrap();
            assert_eq!(UsageKey::for_action(&action).unwrap().0, raw);
            assert_eq!(UsageKey::from_legacy(raw).unwrap().0, raw);
        }
    }
}
