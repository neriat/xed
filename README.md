> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.
# Xed

Xed is a lightweight fork of [Zed](https://github.com/zed-industries/zed) for
viewing code, documents and git state next to a terminal coding agent such as
Claude Code. The agent does the writing; Xed shows what it produced.

It keeps Zed's editor, language support and git tooling, adds viewers for the
files an agent tends to generate, and removes the cloud, AI and collaboration
features a viewer doesn't need.

## What's different from Zed

**Added**

- **Portal sidebar** (`cmd-alt-j`): projects grouped into your own sections,
  with pinning, colour stripes, branch and dirty status, and each repository's
  git worktrees.
- **Viewers.** These open rendered by default, with a switch back to the source:
  - SVG preview (`cmd-shift-v` or the Edit button switches to the text).
  - Jupyter notebook view (`cmd-shift-v` or the Source button shows the JSON).
  - PDF viewer, rendered by Apple's CoreGraphics on macOS or the pure-Rust
    [hayro](https://github.com/LaurenzV/hayro) everywhere else.
  - Images.

  Markdown and CSV/TSV previews open with `cmd-shift-v`; set
  `markdown_preview.open_markdown_files_in_preview` to open Markdown rendered.
- **Live reload:** previews follow files rewritten on disk.
- **Left-side panels:** the project, git and outline panels dock on the left.
- **xed-black**, a port of Cursor Dark, as the default dark theme.

**Removed**

- AI: the agent panel, edit prediction, Copilot and language model providers.
- Collaboration: calls, channels and screen sharing.
- zed.dev accounts, sign-in, telemetry and crash reporting.
- Onboarding, the debugger, the journal, the task runner and the Run menu.
- Remote development (SSH, WSL) and dev containers.

Some removed features are unwired rather than deleted, so that rebasing onto
new Zed releases stays manageable. Nothing in the app opens them.

**Updates:** Xed checks [GitHub releases](https://github.com/neriat/xed/releases)
and offers to open the release page when a newer version is out. It never
downloads or installs anything itself.

## Installing

Xed is built from source. The scripts below are macOS-only; the code itself
stays cross-platform.

```sh
script/xed-signing-identity   # once per machine (see "Signing")
script/xed-bundle --install   # build, bundle and copy to /Applications
```

`--install` also links the `xd` command-line launcher into `~/.local/bin`, so
`xd <path>` opens a folder or file in Xed.

Without `--install`, `script/xed-bundle` leaves the app at `target/Xed.app`.
Builds use the `xed` cargo profile and need a lot of disk: about 15 GB under
`target/`.

### Agent integration

`xd` lets a terminal coding agent drive Xed. Commands follow the pattern
`xd <area> get|set ...`, and `get` prints JSON (`--table` for people).

```sh
xd agent-setup --claude          # install the `xeditor` Claude Code skill
```

This writes `~/.claude/skills/xeditor/SKILL.md`, which teaches Claude Code the
commands below. Use `--project` to install it into `./.claude/skills` instead,
and `--force` to replace an edited copy.

After an Xed update, `xd focus` and `xd portal` print a note on stderr if the
installed skill came from a different version. Run `xd agent-setup --claude` to
update it. Copies you have edited are left alone, and copies installed before
Xed 0.0.4 need `--force` once.

**Focus**: point Xed at code, or ask what you are looking at. Xed updates in
the background and does not take keyboard focus unless `--activate` is given.

```sh
xd focus set src/main.rs:42          # open the file's repo/worktree, move to line 42
xd focus set ../repo-worktree        # switch to that repository or worktree
xd focus set src/main.rs:42 --diff   # show line 42 in the uncommitted changes view
xd focus get                         # print the current focus as JSON
```

`xd focus get` prints:

```json
{
  "workspace_roots": ["/abs/repo"],
  "repository": { "path": "/abs/repo", "branch": "main" },
  "view": "file",
  "path": "/abs/repo/src/main.rs",
  "selection": { "start": { "line": 42, "column": 1 }, "end": { "line": 44, "column": 9 } },
  "selected_text": "..."
}
```

`view` is `file`, `git_diff` or `other`. Lines and columns are 1-based. In the
diff view, lines refer to the file's current contents. `path` is `null` for
unsaved buffers and deleted lines. `xd focus get` exits non-zero when Xed is not
running, without launching it.

**Portal**: list and organize sections, projects and git worktrees. These
commands edit `~/.config/xed/portal.json`, so they work while Xed is closed,
and a running Xed picks up the change immediately. If the sidebar ever looks out
of date, run `xd portal refresh`, or `portal: refresh` from the command palette.
Both reload the Portal in every open window.

```sh
xd portal get                                        # sections → projects → worktrees
xd portal get projects --section Work --pinned
xd portal get worktrees --project xed --hidden
xd portal set section Work --create
xd portal set project ~/code/app --add --section Work
xd portal set project app --pinned true --color blue
xd portal set worktree ~/code/app-wt --hidden true
xd portal refresh                                    # reload the sidebar in a running Xed
```

### Signing

`script/xed-signing-identity` creates a self-signed "Xed Local Signing"
certificate in your login keychain. Every build is signed with it, so macOS
keeps privacy permissions (folder access and the like) across rebuilds.
Without it, builds are signed ad hoc and macOS asks again after each one.

## Settings

Xed reads its settings from `~/.config/xed/settings.json`. Xed-specific
options, with their defaults:

```jsonc
{
  // Open SVG files in the rendered preview.
  "svg_preview": { "open_svg_files_in_preview": true },
  // "auto": Apple's renderer on macOS, hayro elsewhere. Also "native" or "hayro".
  "pdf_viewer": { "renderer": "auto" },
  // Open .ipynb files in the notebook view instead of as raw JSON.
  "jupyter": { "open_notebooks_in_notebook_view": true },
  // Check GitHub for newer Xed releases.
  "auto_update": true
}
```

Everything else follows [Zed's documentation](https://zed.dev/docs).

### Starter config

The maintainer's own setup is a reasonable starting point. Copy it to
`~/.config/xed/settings.json` and `~/.config/xed/keymap.json`.

`settings.json`:

```jsonc
{
  "cli_default_open_behavior": "existing_window",
  "minimap": {
    "show": "always"
  },
  "use_system_window_tabs": true,
  "autosave": "on_focus_change",
  "buffer_font_fallbacks": [
    "JetBrainsMono Nerd Font Mono",
    "Menlo",
    "Monaco",
    "Courier New",
    "monospace"
  ],
  "buffer_font_family": "JetBrains Mono",
  // "..." keeps the default exclusions and adds these.
  "file_scan_exclusions": [
    "**/__pycache__",
    "**/.idea",
    "**/.mypy_cache",
    "**/.pytest_cache",
    "**/.ruff_cache",
    "**/.venv",
    "..."
  ],
  "show_whitespaces": "trailing",
  "base_keymap": "VSCode",
  "icon_theme": "Zed (Default)",
  "ui_font_size": 16,
  "buffer_font_size": 13.0,
  "theme": {
    "mode": "system",
    "light": "Gruvbox Dark",
    "dark": "xed-black"
  },

  // Viewer-oriented layout: all file/git panels on the left (stock default is right).
  "project_panel": { "dock": "left" },
  "git_panel": { "dock": "left" },
  "outline_panel": { "dock": "left" },
  "collaboration_panel": { "button": false },
  // Projects sidebar (cmd-alt-j) on the left; agent panel moved right so it
  // doesn't share the left dock with the explorer.
  "agent": {
    "dock": "right",
    "threads_sidebar": { "position": "left" },
  },
  // Open new projects as entries in the current window's sidebar.
  "default_open_behavior": "existing_window",
  "diff_view_style": "split",
  "git": {
    "date_format": "locale",
    "inline_blame": {
      "enabled": true,
      "show_commit_summary": true,
      "padding": 4,
      "date_style": "relative",
      "delay_ms": 0,
    },
  },
  "telemetry": {
    "diagnostics": false,
    "metrics": false,
  },
}
```

`keymap.json`, on top of the VSCode base keymap, with Cursor-style bindings:

```jsonc
[
  {
    "context": "Workspace",
    "bindings": {
      "alt-s": "workspace::Save",
      // Previous/next project in the sidebar
      "alt-[": "multi_workspace::PreviousProject",
      "alt-]": "multi_workspace::NextProject",
      // Previous/next window tab
      "ctrl-shift-cmd-[": "window::ShowPreviousWindowTab",
      "ctrl-shift-cmd-]": "window::ShowNextWindowTab"
    }
  },
  {
    "context": "Editor",
    "bindings": {
      "alt-w": "editor::SelectLargerSyntaxNode",
      "alt-shift-w": "editor::SelectSmallerSyntaxNode",
      "alt-j": ["editor::SelectNext", { "replace_newest": false }],
      "cmd-j": ["editor::SelectNext", { "replace_newest": false }],
      "alt-c": "editor::Copy",
      "alt-v": "editor::Paste",
      "alt-x": "editor::Cut",
      "alt-z": "editor::Undo",
      "alt-y": "editor::Redo",
      "alt-a": "editor::SelectAll",
      "alt-f": "buffer_search::Deploy",
      // Copy `relative/path.go:167-173` for the selection
      "alt-shift-c": "editor::CopyFileLocation",
      // Copy a GitHub permalink (HEAD sha + line range)
      "alt-shift-p": "editor::CopyPermalinkToLine"
    }
  }
]
```

## Releasing

Xed has its own version number, set in `crates/zed/Cargo.toml` and separate
from Zed's.

```sh
script/xed-release --dry-run   # build and package, print the release notes
script/xed-release             # tag xed-v{version} and publish on GitHub
```

Bump the version before each release; the script refuses to reuse a tag.

## Upstream

Xed tracks Zed's stable releases. The branch `xed` carries Xed's changes on
top of the Zed tag it's based on, and is rebased when a new stable release
lands.

Zed's [development guides](./docs/src/development/macos.md) still apply to
building and testing the code.

## Licensing

Xed is a fork of Zed, by Zed Industries, Inc. Like Zed, its source code is
licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where
marked.

Third-party license attributions are generated with
[`cargo-about`](https://github.com/EmbarkStudios/cargo-about) when the app is
bundled; see **Help > View Dependency Licenses** in the app.
