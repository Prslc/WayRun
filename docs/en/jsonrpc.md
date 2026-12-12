# JSON-RPC 2.0

## Protocol basics

The core (`wayrun --core`, or a `wayrun-core` symlink) speaks
[JSON-RPC 2.0](https://www.jsonrpc.org/specification) over stdin and stdout, and
nothing else. Every line must be one JSON-RPC message. Responses and
notifications are newline-delimited JSON on stdout.

```sh
printf '%s\n' '{"jsonrpc":"2.0","method":"search","params":{"text":"firefox"},"id":1}' | wayrun --core
# -> {"jsonrpc":"2.0","result":[...],"id":1}
```

A line that is not valid JSON is answered with the standard `-32700` parse
error.

## Core methods

| Method | Params | Result |
|--------|--------|--------|
| `search` | `{"text"}` | array of result items; sent as a notification, streams a `results` notification |
| `dismiss` | — | `null` (the launcher closed: drops any search still in flight) |
| `record` | `{"on_click": Action}` | `null` (bumps that command's usage count; a `copy` command is not recorded) |
| `command` | an [`Action`](#actions) object | `null` on success, error `-32000` on a reported execution failure |
| `default` | `{"scope","action_id"}` | `null` after saving the default Enter action, error `-32001` on storage failure. A null or omitted `action_id` clears the default. |
| `list_plugins` | — | plugin metadata; see [schema](#plugin-metadata-list-plugins) |
| `theme` | — | theme colors |
| `ping` | — | `"pong"` |

A request without an `id` is a notification: side effect only, no response.
Unknown methods return `-32601`, malformed requests `-32600`, bad params
`-32602`, and a non-JSON line `-32700`.

For a `command` with an `id`, the core replies with that ID after the handler
returns. A detached launch confirms handoff to the system helper. The launched
application can still fail later. A plugin action waits for the host's reply.

The shell starts each search immediately. When refreshing visible results it
holds the last complete frame for up to 16 ms so fast replies can appear
with the edit. The old rows stop accepting input immediately. If the search
is still pending, the shell hides the list, preview and action panel, holds
the card height and shows a centered indicator 150 ms after the search began.
Consecutive edits share this delay. With reduced motion the indicator is static.
The shell displays only the final results. An Enter press during the wait
applies once to the current query's final results.

Each edit restarts the six-second search deadline and discards any held
Enter press. Partial results keep the original deadline. On timeout the shell
cancels the search, discards any held Enter press and ignores late results.

The shell queues up to 32 outgoing batches and reserves an extra slot for
cancellation or dismissal. Up to 32 commands and default changes can await
replies at once. A launch and its usage record enter the queue together.
When the queue is full the launcher stays open and reports that it is busy.
The writer skips expired batches before sending them.

The launcher hides as soon as a launch is queued. A non-resident launcher
keeps processing replies for up to six seconds from each command's submission.
If the reply is lost, the outcome is unknown and the launcher skips retries
to avoid executing the action twice.

After stdin closes, outstanding `command` calls share five seconds to finish.
The core cancels the remaining calls and gives queued output up to 250 ms more
to flush. Applications already launched can keep running after the core exits.

## Notifications

The core also pushes JSON-RPC notifications, which carry no `id`:

| Method | Params | Meaning |
|--------|--------|---------|
| `theme` | theme colors | the resolved theme, on connect and on every palette change |
| `results` | array of result items | a search payload |
| `results_partial` | array of result items | a streaming search's intermediate payload; the search stays pending |
| `image_ready` | `{"path": "…"}` | a background image fetch landed; the UI reloads that path |

`search` sent **without** an `id` is streaming. The core aborts any pending
search, then answers with a `results` notification. A streaming host may emit
`results_partial` notifications before that final payload. Sent **with** an
`id`, `search` answers synchronously with the array, for one-shot clients.

A streaming caller may include `search_id` as an unsigned 64-bit integer in
the search params. Both result notifications then carry
`{"search_id":17,"items":[…]}` as their params, with the caller's ID echoed
back. A caller can use a new ID for each search and ignore queued results for
earlier searches. Omitting `search_id` keeps the array form shown above.

## Actions

An `Action` is one object tagged by its `type` field (`{"type": …}`). It
describes what a row runs, and appears in three places: the params of `command`,
a result's `on_click`, and a panel entry's `action`.

### Action types

| `type` | Fields | Effect |
|--------|--------|--------|
| `run` | `cmd` | execute a shell command (one shell line) |
| `run_in_terminal` | `cmd`, `keep_open` | run a shell command inside a terminal emulator; with `keep_open` the terminal continues in an interactive `$SHELL` once the command exits |
| `session` | `verb` | run a session verb (`lock`, `suspend`, `reboot`, `shutdown`, `logout`) through the line the desktop needs; KDE asks `org.kde.Shutdown` first |
| `launch` | `desktop_id` | launch an app by desktop id through GLib's `GAppInfo` |
| `copy` | `text` | write the text to the Wayland clipboard |
| `desktop_action` | `desktop_id`, `action_id` | run one `[Desktop Action …]` group |
| `open` | `uri` | open a URI with the default handler (a URL, `file:` or `mailto:`) |
| `open_with` | `desktop_id`, `uri` | open a URI with one named handler instead of the default |
| `reveal` | `uri` | show a file in the file manager (panel-only) |
| `terminal` | `uri` | open a terminal in the URI's directory, its parent for a file (panel-only) |
| `plugin` | `plugin`, `action`, `payload` | hand a named command and its payload to that plugin's host |

### Run and field codes

A `plugin` action's payload is an arbitrary JSON value that the named plugin
interprets. The core only routes it; the host runs it in the plugin's own scope
(see [Commands](#commands)).

`run`'s `cmd` is a whole shell line, and the launcher does not rewrite it. A
`%u`-style field code therefore reaches the shell exactly as typed. Only
`launch` and `desktop_action` read `.desktop` field codes, and both take an
unquoted id.

File URIs are percent-encoded, so paths with spaces or non-ASCII characters
survive. A handler with `Terminal=true` starts inside a terminal.

### search parameters

`search` takes an object with a `text` key holding a non-empty string. An
absent `params`, an empty `text`, a bare string, `{"query": …}` or a non-string
`text` returns `-32602`.

A notification with an empty `text` cancels any pending search, so a cleared
field never receives a stale payload.

## Plugin metadata (`list_plugins`)

`list_plugins` returns an array of plugin objects. There are two shapes.

### Core to client

Called on the core's stdin, it answers with the current registry:

| Key | Type | Meaning |
|-----|------|---------|
| `id` | string | plugin id, matches the `plugins.toml` entry |
| `name` | string | display name |
| `icon` | string | the identity icon spec: absolute path or `builtin:` glyph |
| `keyword` | string | trigger prefix (empty = default) |
| `enabled` | bool | whether the plugin is active |

### External host to core (identity discovery)

When a `plugins.toml` entry declares `command`, the core spawns the host and
calls `list_plugins` once to discover its identity. A Python framework and
example hosts that speak this contract live in the
[WayRun-Plugins](https://github.com/Prslc/WayRun-Plugins) workspace. A Lua plugin
is hosted by the launcher itself and answers the same call; see
[lua.md](lua.md). The response `result` is an array of objects:

| Key | Type | Meaning |
|-----|------|---------|
| `id` | string (required) | plugin id — must match the `plugins.toml` entry id, or the identity is ignored |
| `name` | string | display name (empty → falls back to the configured id) |
| `icon` | string | an absolute path to an icon the host ships (see [Icon specs](#icon-specs)) |
| `description` | string | ready hint shown in the `?` list and the keyword+space hint |
| `api` | number | the plugin API the host targets; absent means `0`, before versioning |

`api` is compared against the launcher's own plugin API version. A mismatch is
logged on stderr and never refuses the plugin, which may still work; the rule
for when the number moves is in [plugins.md](plugins.md).

A host with no `list_plugins`, or with no id matching its entry, still works:
searches are forwarded and results parsed. Its identity falls back to the
configured id with no icon, so `?` and the keyword+space hint show the default
placeholder.

## Default views (top)

A `plugins.toml` entry with a non-empty `keyword` opens when the query is just
that keyword followed by a space, such as `todo `. This works through the
`search` method and the streaming notification alike. Opening a keyword asks
the external host for its **default view**:

```sh
printf '%s\n' '{"jsonrpc":"2.0","method":"top","params":{"plugin":"todo"},"id":1}' | /path/to/todo/main.py
# -> {"jsonrpc":"2.0","result":[{"title":…,"summary":…,"on_click":…,"icon":…}],"id":1}
```

This `top` call goes from the core to the host. A host declares a default view
by serving `top`, registering it through the plugin framework's
`@plugin.method("top")`. The response `result` is an array of result items with
the same [schema](#result-items) as `search`, icons included.

When the host returns a non-empty default view, it replaces the keyword+space
identity hint. In every other case the hint comes from `list_plugins`
(`name` + `description`), which is also the plugin's empty state. Those cases
are a host without `top` (unknown method `-32601`), a failing handler
(`-32603`) and an empty result list.

The core translates its own strings: action titles and the launcher's help line.
Whatever a host sends is relayed as it is, so a host owns the language of its
identity and its rows.

## Commands

A row whose `on_click`, or action, is
`{"type":"plugin","plugin":"todo", …}` sends the named command back to its host
instead of running anything on the core's side:

```sh
printf '%s\n' '{"jsonrpc":"2.0","method":"command","params":{"plugin":"todo","action":"done","payload":{"id":7}},"id":1}' | /path/to/todo/main.py
# -> {"jsonrpc":"2.0","result":null,"id":1}
```

The action name and payload are the plugin's own. The core routes them and runs
the handler in the plugin's scope, so a Lua script's `fs.write`, `env` and
`exec` work as they do in a search. The core waits for the host's reply. A host
error or a missing reply is logged and produces error `-32000` for a launcher
request with an ID. The launcher tracks the reply after hiding the window.

## Streaming searches

A core that supports streaming sends `"stream": true` in a `search` request's
params. A host may then send any number of notifications before its reply:

```json
{"jsonrpc":"2.0","method":"partial","params":{"id":17,"rows":[ … ]}}
```

`rows` is a result-item array with the same schema as the reply, and `id` is the
request's own id. The core checks `jsonrpc`, the request id and the message shape
for every host response. Each valid notification replaces the rows on screen.
The final reply is authoritative and ends the search. An older core never sends
`stream`, so a host treats the absent flag as "answer once".

## Result items

`search`, and a host's `top`, return an array of items. Every item is an object
with these keys. `title`, `summary`, `on_click` and `icon` are always present,
with `null` for an absent optional field. `preview`, `actions` and `icon_shape`
appear only when set.

### Fields

| Key | Type | Meaning |
|-----|------|---------|
| `title` | string | primary label (app name, command, file name, …) |
| `summary` | string \| null | secondary line (command, path, description, …) |
| `on_click` | [`Action`](#actions) \| null | action bound to Enter |
| `icon` | string \| null | the icon spec, an absolute path or a `builtin:` glyph; a host's result may be an `https://` URL the core caches; see [Icon specs](#icon-specs) |
| `icon_shape` | string | optional; `"circle"` clips the icon box to a circle, absent draws the file as it is |
| `preview` | object | optional split-view payload, `{"type":"image","path":"/abs/file.png"}` or `{"type":"text","text":"…","format":"markdown"}`; a host's image path may be an `https://` URL |
| `actions` | array | optional secondary commands for the `Shift+Enter` action panel |

### Previews

A `preview` is tagged by `type`, like an `Action`. `image` carries an absolute
path or, from a host, an `https://` URL that the core fetches into its image
cache. It decodes PNG, SVG, JPEG, WebP, GIF and BMP, and is shown in the right
column for the selected row. `text` carries UTF-8, laid out by the launcher and
capped at 64 KiB.

A text preview's optional `format` is `"plain"`, the default when absent, or
`"markdown"`. An unknown value fails the row like an unknown `icon_shape`.
Markdown renders headings, bold, italic, strikethrough, inline code, code
blocks, ordered and unordered lists, block quotes, thematic breaks and link
text. Tables, images, inline HTML and task lists degrade to plain text in the
same column. An older launcher ignores `format` and shows the source as plain
text. A theme name or a `builtin:` glyph is not a preview.

### Action entries

An `actions` entry is either a command,
`{"title": string, "action": Action, "icon"?: string}`, or a group,
`{"title": string, "children": [ …entries… ]}`, which Enter opens as a further
level of the action panel. Host action icons at every level must be absolute
file paths. The core skips malformed entries, including commands with
nonempty children, and drops groups with no valid children. Valid siblings
remain in their original order.

An entry may also carry `id` (its stable kind), `plugin` (the plugin that
produced the row, which scopes a remembered default) and `default` (true when
Enter runs it). The core assigns `plugin` and `default` at every level and
ignores host-supplied values for these fields. Give each executable entry
a stable `id` to let users make it the default, including inside a group.
Groups only open submenus. If multiple entries match saved defaults, the
first executable match in depth-first panel order wins.

The built-in provider that produced a row adds its type-specific entries: a
file reveal, a copy path, open in terminal, the system's other handlers for the
content type, a `[Desktop Action …]` group, a copy link. A host's rows carry
only the entries the host attaches; the host can declare those kinds itself.

An item without `on_click` is non-interactive, display only.

### Usage counts

`record` bumps the launch count of the command `on_click` names. The counts rank
the default providers' results where they otherwise tie. A `copy` command is
exempt: its value is the copied text, not a target to re-open.

WayRun stores counts and default Enter actions in
`$XDG_STATE_HOME/wayrun/state.db` (by default `~/.local/state/wayrun/state.db`).
On first initialization it imports compatible entries from
`~/.local/share/wayrun/state.db`, falling back to `usage.db` in that directory.
The source file stays in place. Counts for the same command across multiple
titles are added together. A database from a newer schema is left intact.

### Icon specs

Every `icon` the shell receives is an absolute path, or a `builtin:<name>` glyph
the launcher draws from its compiled set.

**External plugin hosts**, a `plugins.toml` entry with `command`, may return a
result's own `icon` as an `https://` URL. The core fetches it in the background
into `$XDG_CACHE_HOME/wayrun/icons` and hands the shell the cached path. A
preview's image `path` may be an `https://` URL handled the same way.

The identity `icon`, an action's `icon` and a preview's local path remain files
the host ships. A `builtin:` glyph, a theme icon name or a `papirus:` spec counts
as no icon.

A row icon that is missing or symbolic falls back to the plugin's identity icon.
When that is missing too, the launcher draws the bundled placeholder.
