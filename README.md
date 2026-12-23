# diffreview

A terminal UI for reviewing git diffs with vim keybindings. You can leave
comments on any line. A model can also split a large diff into ordered review
steps, each with a summary.

![A commit split into six review steps, with the files, summary and diff of the third step](docs/screenshots/split.png)

## Install

```sh
cargo install --locked --path .
```

You need `git` on your `PATH`. For the optional Syntax view (`v`), also install
[Difftastic](https://difftastic.wilfred.me.uk/) (`difft`).

## Quick start

```sh
diffreview               # unstaged changes and new files in the working tree
diffreview --staged      # what is about to be committed
diffreview HEAD          # the commit at HEAD
diffreview main..feat    # everything in a range
diffreview -a HEAD       # split the commit into review steps with a model
```

Move between panes with `h` / `l` and through a list or the diff with `j` /
`k`. Press `?` for help and `q` to quit.

## Usage

```
diffreview [OPTIONS] [REVISION]
diffreview [OPTIONS] <FROM> <TO>
diffreview [OPTIONS] <FORGEJO-PR-URL>
```

| Option | Meaning |
| --- | --- |
| `-s`, `--staged` | review changes staged in the index |
| `-U`, `--context <N>` | lines of context around each change (default 3) |
| `-w`, `--ignore-all-space` | ignore whitespace changes |
| `--no-renames` | do not detect renames |
| `-a`, `--analyze` | split the diff into review steps on startup |
| `--no-ai` | turn off all model calls |
| `--comments-out <PATH>` | write your comments to a file on exit |
| `--no-mouse` | turn off mouse input |
| `--config <PATH>` | read a different config file |

Run `diffreview --help` for the full list.

## Keys

| Key | Action |
| --- | --- |
| `j` / `k` | move down / up |
| `h` / `l`, `Tab` | switch panes |
| `Ctrl-d` / `Ctrl-u` | half page down / up |
| `gg` / `G` | top / bottom |
| `]c` / `[c` | next / previous hunk |
| `zc` / `zo`, `zM` / `zR` | fold / unfold a hunk, or all hunks |
| `/`, `n` / `N` | search the diff, next / previous match |
| `v` | switch between Unified and Syntax view |
| `Enter` | comment on the line under the cursor |
| `a` | split the diff into review steps |
| `A` | split again, ignoring the cached split |
| `S` | pick a step from a popup list |
| `]s` / `[s` | next / previous step |
| `F` | show the data-flow graph |
| `?` | help |
| `q` | quit |

You can also use the mouse to click panes, select items, and scroll.

## Comments

On a diff line, press `Enter`, type your comment, then press `Enter` to save it
or `Esc` to cancel. Use `←` / `→` to move by character while typing. Each time
you save, diffreview copies all of your comments
to the clipboard through OSC 52. Your terminal must allow OSC 52 for this. To
also write the comments to a file on exit, pass `--comments-out PATH`.

![Typing a comment under an added line in the diff](docs/screenshots/comment.png)

## Review steps and the data-flow graph

A model can help with large diffs in two ways:

- **Review steps** (`a`, or `-a` on startup): the diff is split into an
  ordered series of steps, each with its own summary and slice of the diff.
  Every hunk lands in exactly one step, and the status bar confirms the split
  covers the whole diff. Press `S` to pick a step from a popup list: the panes
  follow the selection, `Enter` keeps it and `Esc` goes back.
- **Data-flow graph** (`F`): boxes and arrows showing which functions, types
  and modules now pass data to each other. Select an edge with `j` / `k` and
  press `Enter` to jump to its code, or `y` to copy the graph as Mermaid.

![The data-flow graph of a commit, drawn as boxes and arrows with the selected edge highlighted](docs/screenshots/flow.png)

The 20 most recently used splits and 20 graphs are cached, so asking again for
the same diff with the same model and settings reuses the earlier answer. Press
`A` for a new split, or `r` in the graph to redraw it. The cache is in
`~/.cache/diffreview`, or under `$XDG_CACHE_HOME` if that is set, and holds what
the model wrote but not the diff. Delete the directory to clear it.

The model gets the diff text, but never your comments. Pass `--no-ai` to turn
off all model calls.

### Choosing a model

By default diffreview talks to an OpenAI-compatible server at
`http://127.0.0.1:8080/v1` and uses the first model it lists. To use a hosted
provider, pass `--model` with a vendor prefix; its key is read from that
provider's usual environment variable:

```sh
export ANTHROPIC_API_KEY=...
diffreview --model anthropic/claude-sonnet-4-5 -a HEAD
```

Run `diffreview models` to list known models. For any other OpenAI-compatible
endpoint:

| Flag | Environment | Default |
| --- | --- | --- |
| `--api-base <URL>` | `OPENAI_BASE_URL` | `http://127.0.0.1:8080/v1` |
| `--model <ID>` | `OPENAI_MODEL` | first model the server lists |
| `--api-key <KEY>` | `OPENAI_API_KEY` | none |

`DIFFREVIEW_API_BASE`, `DIFFREVIEW_MODEL` and `DIFFREVIEW_API_KEY` take
precedence over the `OPENAI_*` variables if you need different values for
diffreview.

## Pull requests

diffreview can review a Forgejo pull request by URL:

```sh
diffreview https://git.example.com/owner/repo/pulls/12
```

Public pull requests work without a token. For private ones, and to post your
comments to the pull request, pass `--pr-token`, set `DIFFREVIEW_PR_TOKEN`, or
set `token` under `[forgejo]` in the config. If you have logged in with `tea`,
its saved token for the same host is used automatically.

## Configuration

To make settings permanent, put them in `~/.config/diffreview`, or in
`config.toml` inside that directory if it is a directory:

```toml
auto_split = false            # split every review on startup

[model]
base_url = "http://127.0.0.1:8080/v1"
# model = "anthropic/claude-sonnet-4-5"
```

Command-line flags override environment variables, which override this file.
Prefer the `OPENAI_API_KEY` environment variable to `api_key` in the file, so
the key isn't stored in plain text.

## Claude Code and opencode plugins

Both plugins add a `/diffreview` command that opens diffreview over the current
session and sends your comments to the agent when you quit. It takes the same
arguments as the command line, such as `/diffreview --staged`. Install
diffreview first.

**Claude Code:**

```sh
claude plugin marketplace add /path/to/diffreview
claude plugin install diffreview@diffreview
```

**opencode** 2.x: run the install script from a diffreview checkout. It adds
the checkout's `opencode/` directory to the `plugins` list in
`~/.config/opencode/cli.json` (or `$XDG_CONFIG_HOME/opencode/cli.json`),
preserving any other settings. opencode picks it up without a restart.
In opencode, review steps and the graph use opencode's selected model
and credentials.

```sh
/path/to/diffreview/opencode/install.sh
```

Pass `--uninstall` to remove it, or `--dry-run` to preview the change.
The script points at this checkout, so keep it around; move it and re-run
the script to update the path.

### Choosing a model under opencode

By default the plugin borrows the model currently selected in opencode's
prompt, using opencode's credentials, for review steps and the data-flow
graph. Switching the model in opencode and then running `/diffreview` is
enough; no restart or configuration is needed.

To pin a different model, change the plugin's entry in `cli.json` from a
plain path to object form with a `model` option:

```json
"plugins": [
  { "package": "/path/to/diffreview/opencode", "options": { "model": "provider/model-id" } }
]
```

The value is `provider/model`; the model id may itself contain slashes
(the split is on the first one). It takes precedence over the selected
model, but not over a model chosen for one run: passing `--model`,
`--api-base`, `--api-key`, `--no-ai` or `--offline` to `/diffreview`
skips opencode entirely and uses diffreview's own model settings
instead. Set `"model": false` to always skip opencode. The option has no
variant syntax — a variant is only honoured via the selected model.
Re-running the install script leaves an object-form entry, and its
options, untouched.
