// trace:STORY-4486 | ai:codex
use super::*;
use crate::gate::seat_authority::{current_grant, test_support::mint_grant_for, GRANT_ENV};
use crate::test_env::AmbientGuard;

#[test]
fn direct_interactive_grant_defaults_role_before_posture() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = root.join("home");
    let extra = [("AIDA_HOME", home.to_str())];
    let mut env = AmbientGuard::hermetic_and(root, None, &extra);
    let id = mint_grant_for(root, &current_user_id(None), "advisor", &[]);
    env.set_key(GRANT_ENV, id);
    let direct = current_grant(root).unwrap();
    let mut child = direct.clone();
    child.parent_grant_id = Some("parent".into());
    let mut inline = direct.clone();
    inline.origin = Some("inline".into());
    let expired = crate::gate::seat_authority::grant_check_at(root, direct.expires_at).into_valid();
    assert!(expired.is_none());
    let advisor = Some(&direct);
    let typed = Some("reviewer");
    for (label, typed, spec, tty, grant, expected) in [
        ("typed", typed, false, true, advisor, typed),
        ("spec", None, true, true, advisor, None),
        ("pipe", None, false, false, advisor, None),
        ("direct", None, false, true, advisor, Some("advisor")),
        ("child", None, false, true, Some(&child), None),
        ("origin", None, false, true, Some(&inline), None),
        ("absent", None, false, true, None, None),
        ("expired", None, false, true, expired.as_ref(), None),
    ] {
        let actual = role::agent_new_role(typed, spec, tty, grant);
        assert_eq!(actual.as_deref(), expected, "{label}");
    }

    let config = home.join(".aida");
    std::fs::create_dir_all(&config).unwrap();
    let settings = "[agents.roles.advisor]\ncontained = false\n";
    std::fs::write(config.join("agents.toml"), settings).unwrap();
    let mut options = AgentNewOptions::default();
    options.cwd = Some(root.into());
    let entered = agent_new_role_and_posture(&options, true).unwrap();
    options.role = Some("advisor".into());
    let typed = agent_new_role_and_posture(&options, true).unwrap();
    assert_eq!(typed, (options.role, true));
    assert_eq!(entered, typed);
}
