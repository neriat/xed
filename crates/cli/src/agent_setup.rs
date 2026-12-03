//! `xd agent-setup`: installs integrations that teach coding agents to drive
//! Xed through `xd`.

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

const XEDITOR_SKILL: &str = include_str!("xeditor_skill.md");

#[derive(clap::Args, Debug)]
pub struct AgentSetupArgs {
    /// Install the `xeditor` skill for Claude Code (~/.claude/skills/xeditor).
    #[arg(long)]
    claude: bool,
    /// Install into the current project's .claude/skills instead of your home directory.
    #[arg(long)]
    project: bool,
    /// Overwrite an existing skill file that has different content.
    #[arg(long)]
    force: bool,
}

/// Installs the requested integrations, returning what to print.
pub fn run(args: &AgentSetupArgs, home_dir: &Path, current_dir: &Path) -> Result<String> {
    anyhow::ensure!(
        args.claude,
        "choose an agent to set up, e.g. `xd agent-setup --claude`"
    );
    let skills_dir = if args.project {
        current_dir.join(".claude").join("skills")
    } else {
        home_dir.join(".claude").join("skills")
    };
    let skill_file = install_file(
        &skills_dir.join("xeditor").join("SKILL.md"),
        XEDITOR_SKILL,
        args.force,
    )?;
    Ok(format!(
        "Installed the xeditor skill for Claude Code: {}\nStart a new Claude Code session, then try `/xeditor focus get`.",
        skill_file.display()
    ))
}

fn install_file(path: &Path, contents: &str, force: bool) -> Result<PathBuf> {
    match std::fs::read_to_string(path) {
        Ok(existing) if existing == contents => return Ok(path.to_path_buf()),
        Ok(_) => anyhow::ensure!(
            force,
            "{} already exists with different content (edited, or from another Xed version); pass --force to overwrite it",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, contents).with_context(|| format!("writing {}", path.display()))?;
    Ok(path.to_path_buf())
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

    #[test]
    fn installs_claude_skill() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let skill = home.path().join(".claude/skills/xeditor/SKILL.md");

        assert!(run(&args(false, false, false), home.path(), project.path()).is_err());

        run(&args(true, false, false), home.path(), project.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), XEDITOR_SKILL);
        // Identical content is not an overwrite.
        run(&args(true, false, false), home.path(), project.path()).unwrap();

        std::fs::write(&skill, "edited").unwrap();
        assert!(run(&args(true, false, false), home.path(), project.path()).is_err());
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), "edited");
        run(&args(true, false, true), home.path(), project.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), XEDITOR_SKILL);

        run(&args(true, true, false), home.path(), project.path()).unwrap();
        assert!(
            project
                .path()
                .join(".claude/skills/xeditor/SKILL.md")
                .exists()
        );
    }

    #[test]
    fn skill_has_frontmatter() {
        assert!(XEDITOR_SKILL.starts_with("---\nname: xeditor\n"));
    }
}
