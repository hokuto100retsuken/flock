# flock

A terminal app that runs your coding agents side by side, like lazygit for agents. Works with [Claude Code](https://claude.com/claude-code) and Antigravity CLI (`agy`).

```
┌ Agents ──────────────────────┐ (the selected agent's terminal, full size)
│  1 ⠙ main  Fix the login     │
│  2 ✓ feature/rate-limit  Add │
│                              │
│＋ new                        │
└──────────────────────────────┘
┌ Log: app ────────────────────┐
│14:02 > fix the login redirect│
│14:03 Bash cargo test         │
│  [command]                   │
│  cargo test                  │
│  [result.stdout]             │
│  test result: ok. 3 passed   │
└──────────────────────────────┘
 Alt+j/k move · n new · r resume
 Alt+d diff · w worktree · g log · q detach
```

- The left column shows the agents at the top and the selected agent's log below. Each agent is shown by its current branch (or its folder outside git) and the title of its conversation. The right side is the selected agent's terminal, as is.
- States: `⠋` working / `●` blocked (Claude Code only) / `✓` done (finished while you weren't looking) / `○` idle. They come from the agents' hooks (see [Hooks](#hooks)).
- The log shows each prompt and each tool call with its input and result, expanded, newest at the bottom.
- A background daemon owns the agents. `Alt+q` detaches and the agents keep running; run `flock` again to reattach.

## Install

With Homebrew (macOS / Linux):

```sh
brew install hokuto100retsuken/tap/flock
flock setup        # add the hooks to your Claude Code and Antigravity CLI settings
```

Use the full name: plain `brew install flock` installs an unrelated file-locking tool.

Or download the binary for your platform from [Releases](https://github.com/hokuto100retsuken/flock/releases) and put it on your PATH.

```sh
# macOS (Apple Silicon)
curl -L https://github.com/hokuto100retsuken/flock/releases/latest/download/flock-aarch64-apple-darwin.tar.gz | tar xz -C ~/.local/bin
flock setup        # add the hooks to your Claude Code and Antigravity CLI settings
```

To build from source: `cargo install --git https://github.com/hokuto100retsuken/flock flock`. The Rust version is pinned in `rust-toolchain.toml`.

## Usage

```sh
flock              # start; reattach if running, or reopen the previous agents with their conversations
flock --fresh      # start with a single Claude Code instead of reopening the previous agents
flock history      # list recent Claude Code and Antigravity conversations (used by Resume)
```

| Key | Action |
|---|---|
| `Alt+j` / `Alt+k` | select the next / previous agent |
| `Alt+n` | `＋ new`: pick Claude Code, Antigravity or Resume (`↑` / `↓` or `j` / `k`, `Enter`), then the repository and the branch |
| `Alt+r` | Resume a past conversation |
| `Alt+d` | show the selected agent's `git diff` instead of its terminal |
| `Alt+w` | move the selected agent to a new worktree, with its uncommitted changes and its conversation |
| `Alt+g` | show / hide the log |
| `Alt+q` | detach; the agents keep running |

Everything else goes to the selected agent. You can also click an agent or `＋ new` in the list.

### Choosing the repository

After picking Claude Code or Antigravity in `＋ new`, pick the repository to start in. The folder where you ran `flock` comes first, then the repositories of the running agents, then the ones from `ghq list` (or, without ghq, the folders of your recent conversations). Type to filter, move with `↑` / `↓` and press `Enter`. Typing a path that starts with `/` or `~/` offers that folder. `Esc` cancels.

### Starting an agent in a worktree

After picking the repository, type a branch name and press `Enter`. flock creates a worktree at `<repo>/../<repo>-worktrees/<branch>` and starts the agent there, named after the branch. The branch is created from the current HEAD if it doesn't exist, and an existing worktree folder is reused. Press `Enter` with no name to start in the repository as it is.

### Moving an agent to a worktree

When you started exploring in the main folder and want a branch after all, press `Alt+w`, type a branch name and press `Enter`. flock stops the agent, creates the worktree from the current HEAD (or checks out the branch if it exists), moves the uncommitted changes there with `git stash`, and starts the agent again in the worktree, resuming the same conversation. The main folder goes back to its branch with no changes, so another agent can work there.

- Claude Code keeps a conversation in a folder named after the directory it was started in, and `--resume` only finds it from there. flock moves the conversation file to the worktree's folder under `~/.claude/projects/` (or `$CLAUDE_CONFIG_DIR/projects/`).
- An agent that is working, or that hasn't reported its conversation yet (send it a prompt first), can't be moved.
- If the changes can't be applied in the worktree, they are left in `git stash` and flock tells you. If the worktree can't be created, the agent is resumed in its original folder.
- Claude Code asks whether you trust the new folder the first time.

### Diff

`Alt+d` replaces the terminal with `git diff HEAD` and the untracked files in the selected agent's folder. Scroll with `j` / `k`, `↑` / `↓`, the mouse wheel, `Space` / `b` (page) and `g` / `G` (top / bottom). `r` reloads, and the diff also reloads when the agent finishes a turn. `Esc`, `q` or `Alt+d` goes back to the terminal. Selecting another agent shows its diff.

### Scrolling

The mouse wheel scrolls the selected agent's terminal. While you look back, Claude Code's input box (the lines between the `───` rules and below) stays at the bottom. Typing jumps back to the bottom. If the agent uses the mouse itself (Claude Code's default full-screen mode does), the wheel goes to the agent. The wheel over the log scrolls the log.

### Copying

Drag over the agent's terminal to select text. Releasing the button copies it to the clipboard, and only the agent's terminal is selected, not the list on the left. A click without dragging goes to the agent. Copying uses OSC 52, so the terminal must allow programs to write to the clipboard (Ghostty does by default; in iTerm2, turn on "Applications in terminal may access clipboard"). When an agent copies something itself, flock passes it to the terminal the same way.

To use the terminal's own selection instead, hold `Shift` while dragging (in most terminals).

### Reopening agents

flock saves the agents and their conversations in `~/.local/state/flock/tui.agents`. If the daemon stops (a crash, a reboot), the next `flock` reopens them with `claude --resume <ID>` or `agy --conversation <ID>`. Agents you exit normally are not reopened, and neither are ones that exit right after starting (for example, when their worktree was deleted). `flock --fresh` starts with a single Claude Code instead.

### Resuming past conversations

1. Press `Alt+r` (or pick `Resume` in `＋ new`).
2. Type to filter by title or folder name. `Backspace` deletes a character.
3. Move with `↑` / `↓`, then press `Enter`. The conversation opens as a new agent in its folder. `Esc` closes the list without opening anything.

The list shows up to 50 conversations from all folders, newest first:

- Claude Code: `~/.claude/projects/*/*.jsonl`. The title is the one you set with `/rename`, or the one Claude Code generated. Conversations without a title, and old conversations that were continued in another one, are left out.
- Antigravity CLI: `~/.gemini/antigravity-cli/conversation_summaries.db`, opened read-only. Sub-conversations and empty ones are left out.
- Conversations whose folder no longer exists are left out. Files that can't be read are skipped.

The list comes from `flock history`, which you can also run yourself. It prints one conversation per line, separated by tabs: agent, conversation ID, last updated (local time), folder, and title.

```console
$ flock history
claude	0b6c…	11/13 14:02	/Users/me/src/app	Fix the login redirect
agy	5f2e…	11/13 11:40	/Users/me/src/api	Add rate limiting
```

### With Antigravity CLI

1. Install Antigravity CLI and run `agy` once, so that `~/.gemini` exists.
2. Run `flock setup`. It adds the hooks to `~/.gemini/config/hooks.json`. It skips Antigravity CLI when `~/.gemini` doesn't exist, so run it again if you installed `agy` later.
3. Start an agent with `Alt+n` → `Antigravity`.

Claude Code and Antigravity CLI can run side by side. See [Hooks](#antigravity-cli) for what Antigravity CLI can't report.

### Files

- `~/.local/state/flock/tui.agents`: the agents to reopen
- `~/.local/state/flock/events/`: the details shown in the log (kept for a day)
- `~/.local/state/flock/daemon.log`: the daemon's errors
- `/tmp/flock-<uid>/daemon.sock`: the daemon's socket (`FLOCK_SOCKET` overrides it)

`FLOCK_CLAUDE_COMMAND` sets the command used to start Claude Code (split on spaces).

## Development

```sh
cargo build --release   # target/release/flock
cargo test
```

## Hooks

### Claude Code

`flock setup` adds hooks to `~/.claude/settings.json` that call `flock hook <state>` on each event, using the full path of the binary so it doesn't clash with util-linux's `flock` on Linux (the original is saved as `settings.json.bak`). Hooks of agents not started by flock do nothing.

| Event | State sent |
|---|---|
| `SessionStart` | idle |
| `UserPromptSubmit` / `PostToolUse` | working |
| `Notification` (`permission_prompt`) | blocked |
| `Stop` | stop (idle if you're watching, done otherwise) |
| `SessionEnd` | end (ignored: it also fires on `/clear`) |

Resuming after a permission prompt is shown by switching back to working when the next tool call finishes (`PostToolUse`).

### Antigravity CLI

If `~/.gemini` exists, `flock setup` also adds a hook named `flock` to `~/.gemini/config/hooks.json`.

| Event | State sent |
|---|---|
| `SessionStart` | idle |
| `PreInvocation` / `PostToolUse` | working |
| `Stop` | stop |

Antigravity CLI has no hook for permission prompts or for the end of a session, so it never shows as blocked, and it keeps its last state after `/exit` until the agent exits. Its conversations are reopened with `agy --conversation`.
