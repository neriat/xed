---
name: xeditor
description: Drive the Xed editor from the terminal with the `xd` CLI. Use it to show the user code in Xed (a file, a line, a repository or worktree, or a line in the uncommitted git diff), to find out what the user is looking at or has selected in Xed before explaining it, and to list or organize the Xed Portal (sections, projects, git worktrees). Triggers on "show me in Xed", "open it in Xed", "what am I looking at", "explain my selection", "the code I have open", "hide/show worktree", "move project to section", "refresh the Portal". Usage `/xeditor focus <args>` or `/xeditor portal <args>`.
argument-hint: focus get | focus set <path[:line]> [--diff] | portal get [sections|projects|worktrees] [filters] | portal set <section|project|worktree> ... | portal refresh
---

# xeditor

Xed is the user's editor. It runs next to this terminal. The `xd` CLI controls it. There are two subcommands, `focus` and `portal`. If `/xeditor` was called with arguments, run `xd $ARGUMENTS` and report the result. Otherwise, choose the command that fits the request.

Rules:
- Never pass `--activate` unless the user asks for it. Xed updates in the background so the user can keep typing here.
- Output is JSON. Parse it; don't make the user read raw JSON. Use `--table` only when showing a list to the user.
- A non-zero exit prints a one-line reason, for example "Xed is not running" or "no Portal section named X". Relay it and suggest a fix. Don't retry blindly.
- Lines and columns are 1-based everywhere.

## focus: what the user sees, and pointing at code

`xd focus get` prints what Xed is showing:

```json
{
  "workspace_roots": ["/abs/repo"],
  "repository": { "path": "/abs/repo", "branch": "main" },
  "view": "file",
  "path": "/abs/repo/src/main.rs",
  "selection": { "start": { "line": 42, "column": 1 }, "end": { "line": 50, "column": 2 } },
  "selected_text": "..."
}
```

- `view` is `file`, `git_diff` (the Uncommitted Changes view), or `other`.
- `path` is `null` for unsaved buffers and deleted diff lines.
- `selected_text` is capped at 4 KB. For more context, read the file around `selection`.

Run `xd focus get` before answering anything that refers to the user's current view: "this", "here", "the selected code", "what I'm looking at".

`xd focus set <path>[:line[:column]]` points Xed at code:
- `xd focus set src/lib.rs:120` switches to the file's repository or worktree, opens the file, and moves the cursor to line 120.
- `xd focus set ../repo-feature-wt` switches Xed to that repository or worktree.
- `xd focus set src/lib.rs:120 --diff` shows line 120 inside the Uncommitted Changes view, counting lines in the file's current contents. If the file has no changes, Xed opens it normally and prints a warning.
- `--root <dir>` forces which workspace is used.

When explaining code across several places, move Xed to each place as you discuss it.

## portal: the Portal sidebar of sections, projects and worktrees

The Portal groups project folders (usually git repositories) into named sections. Under each repository it lists that repo's linked git worktrees, some of which may be hidden. These commands edit `~/.config/xed/portal.json`, and they work even when Xed is closed. A running Xed picks up changes immediately.

Reading:
- `xd portal get` prints the whole tree: sections, their projects, and each project's worktrees.
- `xd portal get sections`
- `xd portal get projects [--section NAME] [--pinned | --unpinned]`
- `xd portal get worktrees [--section NAME] [--project PATH|NAME] [--hidden | --visible]`

Projects carry `name`, `path`, `section`, `pinned`, `color`, `branch` and `dirty`. Worktrees carry `path`, `branch`, `dirty`, `hidden`, `project` and `section`.

Editing (each command prints the updated resource):
- `xd portal set section NAME --create | --rename NEW | --collapsed true|false | --move up|down | --delete`. Deleting a section moves its projects to "Unsorted".
- `xd portal set project PATH|NAME --add [--section NAME] | --remove | --section NAME | --name NAME | --clear-name | --pinned true|false | --color red|orange|yellow|green|teal|blue|purple|pink|none | --expanded true|false | --show-hidden true|false`. `--remove` only removes the project from the Portal; the folder is not touched.
- `xd portal set worktree PATH --hidden true|false`

Refreshing:
- `xd portal refresh` reloads the Portal in every open Xed window, including git worktrees and status. Edits normally show up without it. Run it when the user says the Portal looks out of date. It prints nothing on success, and does nothing if Xed is closed.
- In Xed, the user can run `portal: refresh` from the command palette (`cmd-shift-p`).

Before a destructive Portal edit (`--delete`, `--remove`), confirm with the user unless they asked for it explicitly.
