use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use anyhow::Result;
use std::collections::HashSet;

use crate::live::Live;
use crate::plugin::{Match, classify_ci};
use crate::plugin::{Meta, Plugin};
use crate::provider::application::needs_terminal;
use crate::wire::{Action, ResultItem};
use rust_i18n::t;

pub struct Runner {
    meta: Meta,
}

impl Runner {
    pub fn new() -> Self {
        Self {
            meta: Meta {
                id: "runner".into(),
                name: t!("plugin.runner.name").to_string(),
                icon: "builtin:terminal".into(),
                ready: t!("plugin.runner.ready").to_string(),
            },
        }
    }
}

impl Plugin for Runner {
    fn meta(&self) -> &Meta {
        &self.meta
    }

    fn search(
        &self,
        query: &str,
        _full: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ResultItem>>> + Send + '_>> {
        let input = query.to_string();
        Box::pin(async move {
            Ok(tokio::task::spawn_blocking(move || do_search(&input))
                .await
                .unwrap_or_default())
        })
    }
}

/// Split `full` into a command token and trailing args: the first whitespace
/// token is the candidate executable, the rest runs with it.
fn split_command(input: &str) -> (String, String) {
    let trimmed = input.trim();
    match trimmed.find(char::is_whitespace) {
        Some(idx) => (
            trimmed[..idx].to_string(),
            trimmed[idx..].trim().to_string(),
        ),
        None => (trimmed.to_string(), String::new()),
    }
}

/// One executable on `$PATH` with the keys a search matches on, precomputed so
/// a search does not re-lower the whole PATH on every keystroke.
struct Binary {
    name: String,
    name_lower: String,
    path: String,
}

/// Every executable on `$PATH`, first match wins, rescanned when a PATH
/// directory changes. Dot-containing names are skipped as library noise.
fn binaries() -> Arc<Vec<Binary>> {
    static LIST: LazyLock<Live<Vec<Binary>>> = LazyLock::new(|| Live::new(path_roots));
    LIST.get(scan_path)
}

fn path_roots() -> Vec<PathBuf> {
    let path = env::var("PATH").unwrap_or_default();
    let home = env::var("HOME").ok();
    split_path(&path, home.as_deref())
}

fn split_path(path: &str, home: Option<&str>) -> Vec<PathBuf> {
    path.split(':')
        .filter(|raw_dir| !raw_dir.is_empty())
        // expand a leading `~` — shells usually expand PATH at export, be lenient
        .filter_map(|raw_dir| match raw_dir.strip_prefix("~/") {
            Some(rest) => home.map(|h| PathBuf::from(format!("{h}/{rest}"))),
            None => Some(PathBuf::from(raw_dir)),
        })
        .collect()
}

fn scan_path() -> Vec<Binary> {
    let mut seen: HashSet<String> = HashSet::default();
    let mut out = Vec::new();

    for dir in path_roots() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // `std::fs::metadata` follows symlinks: PATH entries are often
            // symlinks to the real binary, so the target's exec bit decides.
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || name.contains('.') {
                continue;
            }
            if seen.insert(name.to_string()) {
                let name_lower = name.to_lowercase();
                out.push(Binary {
                    name: name.to_string(),
                    name_lower,
                    path: path.to_string_lossy().into_owned(),
                });
            }
        }
    }
    out
}

/// The command for a hit: an installed app launches through `gio`, honoring its
/// `Terminal=` and env; anything else needs a tty, so it runs in a terminal.
fn action_for(desktop_id: Option<&str>, terminal: bool, has_args: bool, run_cmd: String) -> Action {
    match desktop_id {
        Some(id) if !has_args => Action::Launch {
            desktop_id: id.to_string(),
        },
        Some(_) if !terminal => Action::Run { cmd: run_cmd },
        _ => Action::RunInTerminal {
            cmd: run_cmd,
            keep_open: false,
        },
    }
}

/// Rows are built only for the winners, so a broad query allocates no row per PATH hit.
const MAX_RESULTS: usize = 20;

fn do_search(input: &str) -> Vec<ResultItem> {
    let (cmd, args) = split_command(input);
    if cmd.is_empty() {
        return Vec::new();
    }

    let query = cmd.to_lowercase();

    // The shared kind ranks first, then the shorter name, so `r cat` leads with
    // `cat`; equal lengths fall to the name, since readdir order is not stable.
    let list = binaries();
    let mut hits: Vec<(Match, &Binary)> = list
        .iter()
        .filter_map(|binary| classify_ci(&binary.name_lower, &query).map(|kind| (kind, binary)))
        .collect();
    hits.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.name.len().cmp(&b.1.name.len()))
            .then_with(|| a.1.name.cmp(&b.1.name))
    });

    if hits.is_empty() {
        return Vec::new();
    }
    crate::provider::application::ensure_apps();

    hits.into_iter()
        .take(MAX_RESULTS)
        .map(|(_, binary)| row_for(binary, &args))
        .collect()
}

/// One hit as a row; a query with args carries them along the command.
fn row_for(binary: &Binary, args: &str) -> ResultItem {
    let run_cmd = if args.is_empty() {
        binary.path.clone()
    } else {
        format!("{} {args}", binary.path)
    };
    let desktop_id = crate::provider::application::desktop_id_for_exec(&binary.name);
    let terminal = !args.is_empty() && desktop_id.as_deref().is_some_and(needs_terminal);
    ResultItem {
        title: binary.name.clone(),
        summary: Some(run_cmd.clone()),
        on_click: Some(action_for(
            desktop_id.as_deref(),
            terminal,
            !args.is_empty(),
            run_cmd,
        )),
        icon: None,
        icon_shape: None,
        preview: None,
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{action_for, split_command, split_path};
    use crate::wire::Action;

    #[test]
    fn an_installed_app_launches_through_gio() {
        assert_eq!(
            action_for(Some("btop.desktop"), true, false, "/usr/bin/btop".into()),
            Action::Launch {
                desktop_id: "btop.desktop".into()
            }
        );
    }

    #[test]
    fn a_terminal_app_with_args_runs_in_a_terminal() {
        assert_eq!(
            action_for(
                Some("nvim.desktop"),
                true,
                true,
                "/usr/bin/nvim main.rs".into()
            ),
            Action::RunInTerminal {
                cmd: "/usr/bin/nvim main.rs".into(),
                keep_open: false,
            }
        );
    }

    #[test]
    fn a_gui_app_with_args_runs_detached() {
        assert_eq!(
            action_for(
                Some("firefox.desktop"),
                false,
                true,
                "/usr/bin/firefox --new-window".into()
            ),
            Action::Run {
                cmd: "/usr/bin/firefox --new-window".into()
            }
        );
    }

    #[test]
    fn a_bare_binary_runs_in_a_terminal() {
        assert_eq!(
            action_for(None, false, true, "/usr/bin/htop".into()),
            Action::RunInTerminal {
                cmd: "/usr/bin/htop".into(),
                keep_open: false,
            }
        );
    }

    #[test]
    fn splits_path_into_roots_in_order() {
        assert_eq!(
            split_path("/usr/bin::/bin:/home/me/bin", None),
            vec![
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/home/me/bin")
            ]
        );
    }

    #[test]
    fn expands_a_leading_home_and_drops_it_without_home() {
        assert_eq!(
            split_path("~/bin:/usr/bin", Some("/home/me")),
            vec![PathBuf::from("/home/me/bin"), PathBuf::from("/usr/bin")]
        );
        assert_eq!(
            split_path("~/bin:/usr/bin", None),
            vec![PathBuf::from("/usr/bin")]
        );
    }

    #[test]
    fn splits_command_and_args() {
        assert_eq!(split_command("htop"), ("htop".into(), String::new()));
        assert_eq!(split_command("htop -c"), ("htop".into(), "-c".into()));
        assert_eq!(
            split_command("nvim  main.rs"),
            ("nvim".into(), "main.rs".into())
        );
        assert_eq!(
            split_command("  git pull --rebase"),
            ("git".into(), "pull --rebase".into())
        );
        assert_eq!(split_command(""), (String::new(), String::new()));
        assert_eq!(split_command("   "), (String::new(), String::new()));
    }
}
