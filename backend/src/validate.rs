//! Validation that the Postgres schema enforced with regular-expression CHECKs. SQLite
//! has no regex operator, so writers call these before inserting or updating:
//!
//! | Column | Rule | Function |
//! | --- | --- | --- |
//! | `bots.color` | `^#[0-9A-Fa-f]{6}$` | [`bot_color`] |
//! | `account_skills.name` | `^[a-z0-9][a-z0-9-]{0,63}$` | [`skill_name`] |
//! | `steering.invoke_skill`, `pending_inputs.invoke_skill` | `^(repo/)?[a-z0-9][a-z0-9-]{0,63}$` | [`invoke_skill`] |
//! | `workspace_checkouts.repo` | `^[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}$` | [`checkout_repo`] |
//! | `workspace_checkouts.dir` | `^[A-Za-z0-9_.-]{1,100}$`, not `.`/`..` | [`checkout_dir`] |
//! | `workspace_checkouts.default_branch` | 1..255 bytes, no leading `-`, no whitespace or control characters | [`branch_name`] |
//!
//! The SQL schema keeps the length and fixed-value parts of these checks.

fn repo_part(part: &str) -> bool {
    (1..=100).contains(&part.len())
        && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}
pub fn bot_color(color: &str) -> bool {
    color.len() == 7 && color.starts_with('#') && color[1..].bytes().all(|b| b.is_ascii_hexdigit())
}
pub fn skill_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}
pub fn invoke_skill(name: &str) -> bool {
    skill_name(name.strip_prefix("repo/").unwrap_or(name))
}
pub fn checkout_repo(repo: &str) -> bool {
    repo.split_once('/')
        .is_some_and(|(owner, name)| repo_part(owner) && repo_part(name))
}
pub fn checkout_dir(dir: &str) -> bool {
    repo_part(dir) && dir != "." && dir != ".."
}
pub fn branch_name(branch: &str) -> bool {
    (1..=255).contains(&branch.len())
        && !branch.starts_with('-')
        && !branch.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_match_the_former_regex_checks() {
        assert!(bot_color("#7c9cff") && bot_color("#ABCDEF"));
        for bad in ["7c9cff", "#7c9cf", "#7c9cffa", "#gggggg", ""] {
            assert!(!bot_color(bad), "{bad}");
        }
        assert!(skill_name("a") && skill_name("0-review") && skill_name(&"a".repeat(64)));
        for bad in ["", "-a", "A", "a_b", "a b", &"a".repeat(65)] {
            assert!(!skill_name(bad), "{bad}");
        }
        assert!(invoke_skill("review") && invoke_skill("repo/review"));
        assert!(!invoke_skill("repo/") && !invoke_skill("other/review") && !invoke_skill("repo/repo/x"));
        assert!(checkout_repo("owner/repo") && checkout_repo("a.b_c-d/e"));
        for bad in ["owner", "owner/", "/repo", "a/b/c", "o wner/repo", &format!("{}/r", "a".repeat(101))] {
            assert!(!checkout_repo(bad), "{bad}");
        }
        assert!(checkout_dir("app") && checkout_dir("repo.git"));
        for bad in [".", "..", "", "a/b", &"a".repeat(101)] {
            assert!(!checkout_dir(bad), "{bad}");
        }
        assert!(branch_name("main") && branch_name("feature/x"));
        for bad in ["", "-x", "a b", "a\tb", "a\u{7}b", "a\u{a0}b", &"a".repeat(256)] {
            assert!(!branch_name(bad), "{bad:?}");
        }
    }
}
