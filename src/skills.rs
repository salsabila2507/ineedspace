//! Bundled skills, seeded into the data folder on first run.
//! Bug bounty first: a finding counts only with a real, repeatable PoC.

use std::fs;
use std::path::Path;

pub const SKILLS: &[(&str, &str)] = &[
    (
        "null200ok",
        include_str!("../assets/skills/null200ok/SKILL.md"),
    ),
    (
        "bug-bounty-recon",
        include_str!("../assets/skills/bug-bounty-recon/SKILL.md"),
    ),
    (
        "evidence-hygiene",
        include_str!("../assets/skills/evidence-hygiene/SKILL.md"),
    ),
];

/// Where a skill came from. Per-agent skills live in
/// `<agent>/skills/<name>/SKILL.md` and shadow a global skill of
/// the same name for that agent only (regression): Scout can carry a
/// recon skill Hunter never sees, and an agent-local edit of a
/// bundled skill wins without touching the shared copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillScope {
    Agent,
    Global,
}

impl SkillScope {
    pub fn label(self) -> &'static str {
        match self { SkillScope::Agent => "this agent", SkillScope::Global => "all agents" }
    }
}

fn skill_names(dir: &Path) -> Vec<String> {
    // Parent symlink refused too: <agent>/skills -> /elsewhere
    // must not read outside the data folder.
    if fs::symlink_metadata(dir).map(|m| m.file_type().is_symlink()).unwrap_or(true) {
        return Vec::new();
    }
    let mut names = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir && skill_readable(&dir.join(e.file_name())) {
                names.push(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    names
}

/// A skill counts only with a readable, non-empty, non-symlink
/// SKILL.md. An empty agent folder must not shadow (and silently
/// delete) the global gate skill of the same name.
fn skill_readable(skill_dir: &Path) -> bool {
    let path = skill_dir.join("SKILL.md");
    match fs::symlink_metadata(&path) {
        Ok(m) => !m.file_type().is_symlink() && m.len() > 0,
        Err(_) => false,
    }
}

/// Skills an agent actually gets, in injection order: bundled
/// first (agent-local override in the bundled slot), then this
/// agent's own skills, then other global skills. Bundled-first
/// is anti-starve: three big agent skills must not push the
/// NULL200OK gate out of the cap. Names match case-insensitively
/// (Windows folders), a name appears once.
pub fn list_skills(data_root: &Path, agent_dir: Option<&Path>) -> Vec<(String, SkillScope)> {
    let own: Vec<String> = agent_dir
        .map(|d| skill_names(&d.join("skills")))
        .unwrap_or_default();
    let global = skill_names(&data_root.join("skills"));
    let find = |list: &[String], name: &str| {
        list.iter().find(|n| n.eq_ignore_ascii_case(name)).cloned()
    };
    let mut out: Vec<(String, SkillScope)> = Vec::new();
    let push = |out: &mut Vec<(String, SkillScope)>, name: String, scope: SkillScope| {
        if !out.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            out.push((name, scope));
        }
    };
    for (bundled, _) in SKILLS {
        if let Some(name) = find(&own, bundled) {
            push(&mut out, name, SkillScope::Agent);
        } else if let Some(name) = find(&global, bundled) {
            push(&mut out, name, SkillScope::Global);
        }
    }
    let mut own_rest: Vec<String> = own.iter()
        .filter(|n| !SKILLS.iter().any(|(b, _)| b.eq_ignore_ascii_case(n)))
        .cloned().collect();
    own_rest.sort();
    for name in own_rest {
        push(&mut out, name, SkillScope::Agent);
    }
    let mut global_rest: Vec<String> = global.iter()
        .filter(|n| !SKILLS.iter().any(|(b, _)| b.eq_ignore_ascii_case(n)))
        .cloned().collect();
    global_rest.sort();
    for name in global_rest {
        push(&mut out, name, SkillScope::Global);
    }
    out
}

/// Skills block injected into every turn: SKILL.md files under
/// `<agent>/skills/` (this agent only) plus `<data>/skills/`
/// (every agent), each capped so one huge skill cannot eat the
/// whole prompt. Symlinked folders/files are refused (same rule
/// as agent files: a planted link must not read outside the data
/// folder). Returns "" when there are no readable skills.
pub fn context_block(data_root: &Path) -> String {
    context_block_for(data_root, None)
}

pub fn context_block_for(data_root: &Path, agent_dir: Option<&Path>) -> String {
    const PER_SKILL: usize = 6_000;
    const TOTAL: usize = 14_000;
    let mut out = String::new();
    for (name, scope) in list_skills(data_root, agent_dir) {
        if out.chars().count() >= TOTAL { break; }
        let base = match scope {
            SkillScope::Agent => agent_dir.unwrap().join("skills"),
            SkillScope::Global => data_root.join("skills"),
        };
        let path = base.join(&name).join("SKILL.md");
        // Guarded open (regression): check-then-open raced a swap
        // to any readable file injected as skill context, or a
        // FIFO hanging the turn. Bounded read as before.
        let Ok(mut f) = crate::store::open_read_guarded(&path) else { continue };
        use std::io::Read;
        let mut bytes = Vec::new();
        if f.by_ref().take(65_536).read_to_end(&mut bytes).is_err() { continue; }
        let body = String::from_utf8_lossy(&bytes).to_string();
        let body = body.trim();
        if body.is_empty() { continue; }
        let capped: String = body.chars().take(PER_SKILL).collect();
        let trunc = if body.chars().count() > PER_SKILL { "\n[skill truncated]" } else { "" };
        out.push_str(&format!("[skill: {name}]\n{capped}{trunc}\n\n"));
    }
    if out.chars().count() > TOTAL {
        let kept: String = out.chars().take(TOTAL).collect();
        return format!("{kept}\n[skills truncated]\n");
    }
    if out.trim().is_empty() { String::new() } else { out }
}

pub fn seed_skills(data_root: &Path) -> std::io::Result<Vec<String>> {
    let mut seeded = Vec::new();
    for (name, body) in SKILLS {
        let dir = data_root.join("skills").join(name);
        fs::create_dir_all(&dir)?;
        // Refuse symlinked skill dirs/files (regression): metadata
        // followed the link, so a non-empty target read as
        // "seeded" while context refused it (skill silently
        // missing), and write_atomic through a linked dir
        // wrote outside the data folder.
        for p in [data_root.join("skills"), dir.clone()] {
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
                _ => return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("skills folder is not a real directory: {}", p.display()))),
            }
        }
        let path = dir.join("SKILL.md");
        if fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("skill file is a symlink, refusing: {}", path.display())));
        }
        // Seed when missing OR empty (a crash mid-seed used to leave
        // a truncated file that "exists" and never got repaired).
        // Non-empty files are the owner's edits: never overwritten.
        // Atomic write so concurrent first-runs cannot interleave.
        let needs_seed = fs::symlink_metadata(&path)
            .map(|m| m.len() == 0).unwrap_or(true);
        if needs_seed {
            crate::store::write_atomic(&path, body.as_bytes())?;
            seeded.push(name.to_string());
        }
    }
    Ok(seeded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_bundled_skills_once() {
        let root = std::env::temp_dir().join(format!(
            "ins-skills-{}",
            crate::store::now_ms()
        ));
        let first = seed_skills(&root).unwrap();
        assert_eq!(first.len(), 3);
        assert!(root.join("skills/null200ok/SKILL.md").exists());
        let second = seed_skills(&root).unwrap();
        assert!(second.is_empty());
        // Owner edit preserved; emptied file repaired.
        let edited = root.join("skills/null200ok/SKILL.md");
        fs::write(&edited, "my edit").unwrap();
        fs::write(root.join("skills/evidence-hygiene/SKILL.md"), "").unwrap();
        let third = seed_skills(&root).unwrap();
        assert_eq!(third, vec!["evidence-hygiene".to_string()]);
        assert_eq!(fs::read_to_string(&edited).unwrap(), "my edit");
        assert!(!fs::read_to_string(root.join("skills/evidence-hygiene/SKILL.md")).unwrap().is_empty());
    }

    #[test]
    fn per_agent_skills_shadow_global_and_stay_isolated() {
        let root = std::env::temp_dir().join(format!(
            "ins-skills-agent-{}",
            crate::store::now_ms()
        ));
        seed_skills(&root).unwrap();
        let scout = root.join("agents/scout-1");
        let hunter = root.join("agents/hunter-1");
        // Scout-only skill + Scout-local override of a bundled one.
        fs::create_dir_all(scout.join("skills/recon-only")).unwrap();
        fs::write(scout.join("skills/recon-only/SKILL.md"), "SCOUT-ONLY-SKILL").unwrap();
        fs::create_dir_all(scout.join("skills/null200ok")).unwrap();
        fs::write(scout.join("skills/null200ok/SKILL.md"), "SCOUT-NULL-OVERRIDE").unwrap();
        fs::create_dir_all(&hunter).unwrap();

        let scout_block = context_block_for(&root, Some(&scout));
        assert!(scout_block.contains("SCOUT-ONLY-SKILL"), "{scout_block}");
        assert!(scout_block.contains("SCOUT-NULL-OVERRIDE"), "{scout_block}");
        assert_eq!(scout_block.matches("[skill: null200ok]").count(), 1, "shadowed once");
        // Bundled gate skills inject first (anti-starve); the
        // agent-only skill follows them.
        assert!(scout_block.find("SCOUT-NULL-OVERRIDE").unwrap()
            < scout_block.find("recon-only").unwrap());

        let hunter_block = context_block_for(&root, Some(&hunter));
        assert!(!hunter_block.contains("SCOUT-ONLY-SKILL"), "leaked to Hunter");
        assert!(!hunter_block.contains("SCOUT-NULL-OVERRIDE"), "override leaked");
        assert!(hunter_block.contains("[skill: null200ok]"), "global still applies");

        let listed = list_skills(&root, Some(&scout));
        assert_eq!(listed[0], ("null200ok".to_string(), SkillScope::Agent));
        assert!(listed.iter().any(|(n, s)| n == "recon-only" && *s == SkillScope::Agent));
        assert!(listed.iter().any(|(n, s)| n == "evidence-hygiene" && *s == SkillScope::Global));
        assert_eq!(listed.iter().filter(|(n, _)| n == "null200ok").count(), 1);
    }
}
