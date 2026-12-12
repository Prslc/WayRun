use serde::{Deserialize, Serialize};

/// The plugin API version this launcher speaks; what a host or Lua plugin
/// reports is compared against it, and a mismatch is logged rather than refused.
pub const PLUGIN_API: u32 = 1;

/// One thing a row can do: what Enter or an action runs. Internally tagged, so
/// the wire carries `{"type":"run","cmd":"…"}` rather than a scheme string.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    Run {
        cmd: String,
    },
    /// Run a command inside a terminal emulator, for a binary that needs a tty.
    RunInTerminal {
        cmd: String,
        /// Continue in an interactive shell once the command exits.
        #[serde(default, skip_serializing_if = "is_false")]
        keep_open: bool,
    },
    /// A session verb the executor resolves for this desktop when it runs.
    Session {
        verb: SessionVerb,
    },
    Launch {
        desktop_id: String,
    },
    Copy {
        text: String,
    },
    DesktopAction {
        desktop_id: String,
        action_id: String,
    },
    Reveal {
        uri: String,
    },
    Terminal {
        uri: String,
    },
    Open {
        uri: String,
    },
    /// Open one URI with a named handler instead of the default one.
    OpenWith {
        desktop_id: String,
        uri: String,
    },
    /// Hand a named command back to its plugin's host, with a payload only the
    /// plugin interprets; the host runs it in the plugin's own sandbox.
    Plugin {
        plugin: String,
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<serde_json::Value>,
    },
}

/// The session verbs a row can ask for; the executor picks the line this
/// desktop needs, so a row never carries a desktop-specific command.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionVerb {
    Lock,
    Suspend,
    Reboot,
    Shutdown,
    Logout,
}

impl Action {
    /// Canonical key for the usage database; internal, never emitted.
    pub fn key(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// One action-panel entry: a leaf runs its `action`, a group opens its
/// `children` as a further panel level.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ActionItem {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
    /// The entries a group opens on Enter; empty for a leaf.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ActionItem>,
    /// The icon spec; the core resolves system lookups and passes a `builtin:`
    /// glyph through, like a row's `icon`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The stable action kind (`reveal`, `terminal`, …) a remembered default
    /// names; a host may omit it, and then the action cannot be made default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The plugin that owns the action, so the shell can scope a default to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Whether Enter runs this action, when its plugin has a remembered default.
    #[serde(default, skip_serializing_if = "is_false")]
    pub default: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// How the launcher renders a text preview; absent reads as `Plain`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextFormat {
    #[default]
    Plain,
    Markdown,
}

fn is_plain(format: &TextFormat) -> bool {
    *format == TextFormat::Plain
}

/// What the selected row shows beside the list, tagged by `type` like `Action`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Preview {
    Image {
        path: String,
    },
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "is_plain")]
        format: TextFormat,
    },
}

/// The shape an icon box is clipped to; absent draws the icon as it is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum IconShape {
    #[default]
    Square,
    Circle,
}

/// One result row, shared by the core, the shell and the UI.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ResultItem {
    pub title: String,
    pub summary: Option<String>,
    pub on_click: Option<Action>,
    pub icon: Option<String>,
    /// Clip the icon box to this shape; absent draws the file as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_shape: Option<IconShape>,
    /// An optional split-view payload for the selected row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Preview>,
    /// Secondary commands for the row's action panel. Built-ins are attached by
    /// the core before emitting; a host may supply its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<ActionItem>,
}

/// Notifications in either direction omit the JSON-RPC request id.
#[derive(Serialize)]
pub struct RpcNotification<T> {
    jsonrpc: &'static str,
    method: &'static str,
    params: T,
}

impl<T> RpcNotification<T> {
    pub fn new(method: &'static str, params: T) -> Self {
        Self {
            jsonrpc: "2.0",
            method,
            params,
        }
    }

    pub fn with_id(self, id: u64) -> RpcRequest<T> {
        RpcRequest { id, message: self }
    }
}

#[derive(Serialize)]
pub struct RpcRequest<T> {
    id: u64,
    #[serde(flatten)]
    message: RpcNotification<T>,
}

/// Search params. The shell borrows the text; the core owns it while dispatching.
/// The optional stream identifier is independent of the JSON-RPC request id.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchQuery<T = String> {
    pub text: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_id: Option<u64>,
}

/// Result notification params for a search that supplied its own `search_id`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchResults<T> {
    pub search_id: u64,
    pub items: T,
}

/// Usage belongs to the row's own command, not necessarily the action executed.
#[derive(Serialize, Deserialize, Debug)]
pub struct RecordParams<T = Action> {
    pub on_click: T,
}

/// A null or omitted action id clears the scope's default Enter action.
#[derive(Serialize, Deserialize, Debug)]
pub struct DefaultParams<'a> {
    pub scope: &'a str,
    pub action_id: Option<&'a str>,
}

/// The `theme` notification's params. Every role is optional, so a partial
/// payload still applies; the shell draws only the roles it models.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ThemeConfig {
    /// `"dark"` or `"light"`: which palette was resolved, so a host's per-mode
    /// overrides can follow. Absent means the host did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_primary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

/// The glyphs a `builtin:<name>` icon spec can name, bare; the shell renders
/// each from its own compiled copy of the SVGs.
pub const BUILTIN_GLYPHS: &[&str] = &[
    "app",
    "calculator",
    "copy",
    "file",
    "folder",
    "lock",
    "logout",
    "open",
    "power",
    "reboot",
    "reveal",
    "suspend",
    "terminal",
];

/// The spec a missing icon falls back to; its name is in [`BUILTIN_GLYPHS`].
pub const BUILTIN_FALLBACK: &str = "builtin:app";

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_plugin_action_carries_its_payload_and_omits_an_absent_one() {
        let action = Action::Plugin {
            plugin: "note".into(),
            action: "new".into(),
            payload: Some(json!({ "title": "x" })),
        };
        assert_eq!(
            serde_json::to_value(&action).unwrap(),
            json!({
                "type": "plugin",
                "plugin": "note",
                "action": "new",
                "payload": { "title": "x" },
            })
        );

        let bare = Action::Plugin {
            plugin: "note".into(),
            action: "new".into(),
            payload: None,
        };
        let value = serde_json::to_value(&bare).unwrap();
        assert_eq!(
            value,
            json!({ "type": "plugin", "plugin": "note", "action": "new" })
        );
    }

    #[test]
    fn notifications_keep_params_on_one_line_without_a_request_id() {
        let query = SearchQuery {
            text: "first\nsecond",
            search_id: Some(17),
        };
        let line = serde_json::to_string(&RpcNotification::new("search", query)).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            json!({
                "jsonrpc": "2.0",
                "method": "search",
                "params": {"text": "first\nsecond", "search_id": 17},
            })
        );
        assert_eq!(
            serde_json::to_value(RpcNotification::new("dismiss", ())).unwrap(),
            json!({"jsonrpc": "2.0", "method": "dismiss", "params": null})
        );
    }

    #[test]
    fn search_params_round_trip_borrowed_text_and_optional_stream_ids() {
        for (text, search_id, expected) in [
            ("foo bar", None, json!({"text": "foo bar"})),
            (
                "foo bar",
                Some(17),
                json!({"text": "foo bar", "search_id": 17}),
            ),
            ("", Some(18), json!({"text": "", "search_id": 18})),
        ] {
            let params = serde_json::to_value(SearchQuery { text, search_id }).unwrap();
            assert_eq!(params, expected);
            let query: SearchQuery = serde_json::from_value(params).unwrap();
            assert_eq!(query.text, text);
            assert_eq!(query.search_id, search_id);
        }
    }

    #[test]
    fn a_session_verb_round_trips_and_keys_itself() {
        let action = Action::Session {
            verb: SessionVerb::Reboot,
        };
        let value = json!({ "type": "session", "verb": "reboot" });
        assert_eq!(serde_json::to_value(&action).unwrap(), value);
        assert_eq!(serde_json::from_value::<Action>(value).unwrap(), action);
        assert_eq!(action.key(), r#"{"type":"session","verb":"reboot"}"#);
    }

    #[test]
    fn a_terminal_run_keeps_its_key_and_round_trips_keep_open() {
        let plain = json!({ "type": "run_in_terminal", "cmd": "htop" });
        let action: Action = serde_json::from_value(plain.clone()).unwrap();
        assert_eq!(
            action,
            Action::RunInTerminal {
                cmd: "htop".into(),
                keep_open: false,
            }
        );
        assert_eq!(serde_json::to_value(&action).unwrap(), plain);
        assert_eq!(action.key(), r#"{"type":"run_in_terminal","cmd":"htop"}"#);

        let kept = json!({ "type": "run_in_terminal", "cmd": "pacman -S x", "keep_open": true });
        let action: Action = serde_json::from_value(kept.clone()).unwrap();
        assert_eq!(serde_json::to_value(&action).unwrap(), kept);
    }

    #[test]
    fn a_row_omits_an_unset_icon_shape() {
        let row = ResultItem {
            title: "x".into(),
            summary: None,
            on_click: None,
            icon: None,
            icon_shape: None,
            preview: None,
            actions: Vec::new(),
        };
        let value = serde_json::to_value(&row).unwrap();
        assert!(value.get("icon_shape").is_none());
    }

    #[test]
    fn a_circle_icon_shape_round_trips() {
        let row: ResultItem = serde_json::from_value(json!({
            "title": "x",
            "summary": null,
            "on_click": null,
            "icon": "/a.png",
            "icon_shape": "circle",
        }))
        .unwrap();
        assert_eq!(row.icon_shape, Some(IconShape::Circle));
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(value["icon_shape"], "circle");
    }

    #[test]
    fn a_text_preview_defaults_to_plain_and_omits_the_key() {
        let preview: Preview = serde_json::from_value(json!({
            "type": "text",
            "text": "body",
        }))
        .unwrap();
        assert_eq!(
            preview,
            Preview::Text {
                text: "body".into(),
                format: TextFormat::Plain,
            }
        );
        assert_eq!(
            serde_json::to_value(&preview).unwrap(),
            json!({ "type": "text", "text": "body" })
        );
    }

    #[test]
    fn a_markdown_text_preview_round_trips() {
        let preview = Preview::Text {
            text: "# title".into(),
            format: TextFormat::Markdown,
        };
        let value = serde_json::to_value(&preview).unwrap();
        assert_eq!(
            value,
            json!({ "type": "text", "text": "# title", "format": "markdown" })
        );
        assert_eq!(serde_json::from_value::<Preview>(value).unwrap(), preview);
    }

    #[test]
    fn an_unknown_text_format_fails_the_row() {
        let parsed = serde_json::from_value::<ResultItem>(json!({
            "title": "x",
            "summary": null,
            "on_click": null,
            "icon": null,
            "preview": { "type": "text", "text": "x", "format": "html" },
        }));
        assert!(parsed.is_err());
    }
}
