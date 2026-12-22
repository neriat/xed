//! `xd agent-setup`: installs integrations that teach coding agents to drive
//! Xed through `xd`.

use anyhow::{Context as _, Result};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};

const XEDITOR_SKILL: &str = include_str!("xeditor_skill.md");
const STAMP_PREFIX: &str = "\n<!-- xd-agent-setup sha256:";

#[derive(clap::Args, Debug)]
pub struct AgentSetupArgs {
    /// Install the `xeditor` skill for Claude Code (~/.claude/skills/xeditor).
    #[arg(long)]
    claude: bool,
    /// Install into the current project's .claude/skills instead of your home directory.
    #[arg(long)]
    project: bool,
    /// Overwrite a skill file that was edited, or installed before Xed 0.0.4.
    /// An outdated skill that wasn't edited is updated without this.
    #[arg(long)]
    force: bool,
}

/// Installs the requested integrations, returning what to print.
pub fn run(args: &AgentSetupArgs, home_dir: &Path, current_dir: &Path) -> Result<String> {
    anyhow::ensure!(
        args.claude,
        "choose an agent to set up, e.g. `xd agent-setup --claude`"
    );
    let base_dir = if args.project { current_dir } else { home_dir };
    let skill_file = skill_path(base_dir);
    install_skill(&skill_file, args.force)?;
    Ok(format!(
        "Installed the xeditor skill for Claude Code: {}\nStart a new Claude Code session, then try `/xeditor focus get`.",
        skill_file.display()
    ))
}

/// Notes for stderr about installed skills that don't match this version of
/// `xd`. Never fails, so that a stale or unreadable skill can't break the
/// command the user actually ran.
pub fn outdated_skill_notes(home_dir: &Path, current_dir: &Path) -> Vec<String> {
    let mut locations = vec![(home_dir, "xd agent-setup --claude")];
    if current_dir != home_dir {
        locations.push((current_dir, "xd agent-setup --claude --project"));
    }
    locations
        .into_iter()
        .filter_map(|(base_dir, command)| {
            let path = skill_path(base_dir);
            let advice = match skill_status(&path) {
                Ok(SkillStatus::Missing | SkillStatus::Current | SkillStatus::Edited) => {
                    return None;
                }
                Ok(SkillStatus::Outdated) => format!("run `{command}` to update it"),
                Ok(SkillStatus::Unstamped) => {
                    format!("run `{command} --force` to update it, overwriting any edits")
                }
                Err(error) => {
                    return Some(format!(
                        "note: could not check whether the xeditor skill is up to date: {error:#}"
                    ));
                }
            };
            Some(format!(
                "note: the xeditor skill at {} was installed by a different version of Xed; {advice}",
                path.display()
            ))
        })
        .collect()
}

#[derive(Debug, PartialEq)]
enum SkillStatus {
    Missing,
    /// Has the text built into this binary, stamped or not.
    Current,
    /// Installed by another version and not edited since.
    Outdated,
    /// Changed after it was installed.
    Edited,
    /// Differs, but predates stamping, so it may be outdated, edited, or both.
    Unstamped,
}

fn skill_path(base_dir: &Path) -> PathBuf {
    base_dir.join(".claude/skills/xeditor/SKILL.md")
}

fn skill_status(path: &Path) -> Result<SkillStatus> {
    let installed = match std::fs::read_to_string(path) {
        Ok(installed) => installed,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SkillStatus::Missing);
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    if installed == XEDITOR_SKILL || installed == stamped(XEDITOR_SKILL) {
        return Ok(SkillStatus::Current);
    }
    let Some((text, _)) = installed.rsplit_once(STAMP_PREFIX) else {
        return Ok(SkillStatus::Unstamped);
    };
    Ok(if installed == stamped(text) {
        SkillStatus::Outdated
    } else {
        SkillStatus::Edited
    })
}

/// Appends a hash of `text`, which later tells an outdated skill, safe to
/// replace, from one the user has edited.
fn stamped(text: &str) -> String {
    format!(
        "{text}{STAMP_PREFIX}{:x} -->\n",
        Sha256::digest(text.as_bytes())
    )
}

fn install_skill(path: &Path, force: bool) -> Result<()> {
    match skill_status(path)? {
        SkillStatus::Missing | SkillStatus::Current | SkillStatus::Outdated => {}
        SkillStatus::Edited | SkillStatus::Unstamped => anyhow::ensure!(
            force,
            "{} already exists with different content (edited, or from another Xed version); pass --force to overwrite it",
            path.display()
        ),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, stamped(XEDITOR_SKILL))
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(claude: bool, project: bool, force: bool) -> AgentSetupArgs {
        AgentSetupArgs {
            claude,
            project,
            force,
        }
    }

    fn write_skill(base_dir: &Path, contents: &str) -> PathBuf {
        let path = skill_path(base_dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn installs_claude_skill() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();

        assert!(run(&args(false, false, false), home.path(), project.path()).is_err());
        assert!(outdated_skill_notes(home.path(), project.path()).is_empty());

        for (use_project, base_dir) in [(false, home.path()), (true, project.path())] {
            run(&args(true, use_project, false), home.path(), project.path()).unwrap();
            assert_eq!(
                std::fs::read_to_string(skill_path(base_dir)).unwrap(),
                stamped(XEDITOR_SKILL)
            );
        }
        assert!(outdated_skill_notes(home.path(), project.path()).is_empty());
        run(&args(true, false, false), home.path(), project.path()).unwrap();
    }

    #[test]
    fn detects_outdated_and_edited_skills() {
        let old = "---\nname: xeditor\n---\nold text\n";
        let current = stamped(XEDITOR_SKILL);
        // (installed file, status, replaced without --force, advice in the note)
        let cases = [
            (XEDITOR_SKILL.to_string(), SkillStatus::Current, true, None),
            (
                stamped(old),
                SkillStatus::Outdated,
                true,
                Some("`xd agent-setup --claude`"),
            ),
            (
                stamped(old).replace("old text", "my text"),
                SkillStatus::Edited,
                false,
                None,
            ),
            (
                format!("{current}my notes\n"),
                SkillStatus::Edited,
                false,
                None,
            ),
            (
                old.to_string(),
                SkillStatus::Unstamped,
                false,
                Some("`xd agent-setup --claude --force`"),
            ),
        ];
        for (installed, status, replaced_without_force, advice) in cases {
            let home = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let path = write_skill(home.path(), &installed);
            assert_eq!(skill_status(&path).unwrap(), status);

            let notes = outdated_skill_notes(home.path(), project.path());
            match advice {
                Some(advice) => {
                    assert_eq!(notes.len(), 1, "{status:?}");
                    assert!(notes[0].contains(advice), "{}", notes[0]);
                }
                None => assert!(notes.is_empty(), "{status:?}: {notes:?}"),
            }

            let result = run(&args(true, false, false), home.path(), project.path());
            assert_eq!(result.is_ok(), replaced_without_force, "{status:?}");
            if !replaced_without_force {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), installed);
                run(&args(true, false, true), home.path(), project.path()).unwrap();
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), current);
        }
    }

    #[test]
    fn checks_the_project_skill() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_skill(project.path(), &stamped("old text\n"));

        let notes = outdated_skill_notes(home.path(), project.path());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("`xd agent-setup --claude --project`"));
        // Running from the home directory must not report the same file twice.
        assert_eq!(
            outdated_skill_notes(project.path(), project.path()).len(),
            1
        );
    }

    #[test]
    fn unreadable_skill_is_reported_without_failing() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(skill_path(home.path())).unwrap();
        let notes = outdated_skill_notes(home.path(), home.path());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("could not check"), "{}", notes[0]);
    }

    #[test]
    fn skill_has_frontmatter() {
        assert!(stamped(XEDITOR_SKILL).starts_with("---\nname: xeditor\n"));
    }
}
