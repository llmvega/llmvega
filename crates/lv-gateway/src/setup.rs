//! `llmvega setup`: a first start that is safe by default. `init` generates the secrets and a
//! starter configuration; `owner` issues the one invitation that makes the first owner, after
//! which the master key can be removed.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
};

use rand::Rng as _;

use crate::{AppState, session};

/// Secrets made for a new instance.
pub struct Secrets {
    pub master_key: String,
    pub key_pepper: String,
    pub secrets_key: String,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill(&mut buf[..]);
    hex::encode(buf)
}

impl Secrets {
    pub fn generate() -> Self {
        Self {
            master_key: format!("sk-admin-{}", random_hex(24)),
            key_pepper: random_hex(32),
            secrets_key: random_hex(32),
        }
    }
}

const STARTER_CONFIG: &str = r#"# LLMVega configuration, written by `llmvega setup init`.
# Secrets are read from the environment (see llmvega.env); never put their values here.
server:
  host: 0.0.0.0
  port: 4000
  # The address people open the dashboard at, for links in invitation and password mails.
  # public_url: https://llmvega.example.com
auth:
  # Bootstraps the first owner. Remove it once `llmvega setup owner` has made one.
  master_key: "${env:LV_MASTER_KEY}"
  key_pepper: "${env:LV_KEY_PEPPER}"
secrets:
  active: k1
  keys:
    k1: "${env:LV_SECRETS_KEY}"
database:
  url: "${env:LV_DATABASE_URL}"
model_groups:
  - name: gpt-4o-mini
    deployments:
      - provider: openai
        model: gpt-4o-mini
        api_key: "${env:OPENAI_API_KEY}"
"#;

/// Writes `llmvega.env` (readable only by its owner) and, unless one exists, `llmvega.yaml` into
/// `dir`. Refuses to replace an existing `llmvega.env`, whose secrets protect stored data.
pub fn init(dir: &Path, secrets: &Secrets) -> Result<Vec<PathBuf>, String> {
    let env_path = dir.join("llmvega.env");
    if env_path.exists() {
        return Err(format!(
            "{} already exists; its secrets protect data already stored, so it is never replaced",
            env_path.display()
        ));
    }
    let env = format!(
        "# Secrets for LLMVega, written by `llmvega setup init`. Keep this file private and backed up:\n\
         # without LV_KEY_PEPPER and LV_SECRETS_KEY, keys and stored secrets cannot be read.\n\
         LV_MASTER_KEY={}\nLV_KEY_PEPPER={}\nLV_SECRETS_KEY={}\n\
         # LV_DATABASE_URL=postgres://llmvega:...@localhost:5432/llmvega\n# OPENAI_API_KEY=\n",
        secrets.master_key, secrets.key_pepper, secrets.secrets_key
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&env_path).map_err(|e| format!("cannot write {}: {e}", env_path.display()))?;
    file.write_all(env.as_bytes()).map_err(|e| format!("cannot write {}: {e}", env_path.display()))?;
    let mut written = vec![env_path];
    let config_path = dir.join("llmvega.yaml");
    if !config_path.exists() {
        std::fs::write(&config_path, STARTER_CONFIG)
            .map_err(|e| format!("cannot write {}: {e}", config_path.display()))?;
        written.push(config_path);
    }
    Ok(written)
}

/// An invitation that makes `email` the owner of the whole instance: its token, the link to open
/// when the dashboard's address is known, and when it expires. Refused once an owner exists.
pub async fn first_owner(
    state: &AppState,
    email: &str,
) -> Result<(String, Option<String>, chrono::DateTime<chrono::Utc>), String> {
    let store = state.store.as_ref().ok_or("the config has no `database` section")?;
    let pepper = state.key_pepper.as_deref().ok_or("`auth.key_pepper` is not configured")?;
    let email = email.trim();
    if !email.contains('@') || email.len() > 254 {
        return Err(format!("`{email}` is not an email address"));
    }
    if store.instance_owner_exists().await.map_err(|e| e.to_string())? {
        return Err("this instance already has an owner: invite more people from the dashboard".into());
    }
    let token = session::new_invitation_token();
    let actor = lv_store::Actor { kind: "setup", id: "llmvega setup owner".into(), request_id: None, if_match: None };
    let invitation = store
        .create_invitation(
            &actor,
            lv_store::NewInvitation {
                token_hash: session::invitation_hash(pepper, &token),
                email: email.to_string(),
                organization_id: None,
                team_id: None,
                role_id: Some("owner".into()),
                expires_at: chrono::Utc::now() + chrono::Duration::days(7),
            },
        )
        .await
        .map_err(|e| format!("cannot make the invitation: {e}"))?;
    let link = state
        .public_url
        .as_deref()
        .map(|base| format!("{}/accept-invitation?token={token}", base.trim_end_matches('/')));
    Ok((token, link, invitation.expires_at))
}

/// Makes `email` the instance's owner, with `password`, unless an owner exists already: for
/// `auth.first_owner`, so an instance started from an app store can be signed in to straight away.
/// Goes through the same invitation as `llmvega setup owner`, accepted here, so the password rules,
/// the audit log and new users' defaults all apply. Whether it made the owner.
pub async fn make_first_owner(state: &AppState, email: &str, password: &str) -> Result<bool, String> {
    let store = state.store.as_ref().ok_or("auth.first_owner needs a `database`")?;
    if store.instance_owner_exists().await.map_err(|e| e.to_string())? {
        return Ok(false);
    }
    let email = email.trim();
    session::check_password_policy(password, email)
        .map_err(|p| format!("auth.first_owner.password: {}", p.detail()))?;
    let pepper = state.key_pepper.as_deref().ok_or("`auth.key_pepper` is not configured")?;
    let (token, _, _) = first_owner(state, email).await?;
    let hash_key = session::invitation_hash(pepper, &token);
    let password_hash =
        session::hash_password(state, password.to_string()).await.map_err(|p| p.detail().to_string())?;
    let actor = lv_store::Actor { kind: "setup", id: "auth.first_owner".into(), request_id: None, if_match: None };
    let (user, _) = store
        .accept_invitation(&actor, &hash_key, None, None, Some(password_hash.as_str()))
        .await
        .map_err(|e| format!("cannot make the first owner: {e}"))?;
    state.auth_cache.clear();
    crate::runtime::apply_user_defaults(state, &actor, user.id).await;
    Ok(true)
}

/// Whether the instance can be administered: by the master key, or by an owner who has signed up.
pub async fn has_administrator(state: &AppState) -> Result<bool, String> {
    if state.master_key.is_some() {
        return Ok(true);
    }
    match &state.store {
        Some(store) => store.instance_owner_exists().await.map_err(|e| e.to_string()),
        None => Ok(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_secrets_pass_the_production_checks_and_are_written_privately() {
        let secrets = Secrets::generate();
        assert_ne!(secrets.key_pepper, Secrets::generate().key_pepper);
        let dir = std::env::temp_dir().join(format!("lv-setup-{}", random_hex(8)));
        std::fs::create_dir_all(&dir).unwrap();
        let written = init(&dir, &secrets).unwrap();
        assert_eq!(written.len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&written[0]).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // The starter config, with the generated secrets, is one a production instance accepts.
        let vars = [
            ("LV_MASTER_KEY", secrets.master_key.as_str()),
            ("LV_KEY_PEPPER", secrets.key_pepper.as_str()),
            ("LV_SECRETS_KEY", secrets.secrets_key.as_str()),
            ("LV_DATABASE_URL", "postgres://localhost/llmvega"),
            ("OPENAI_API_KEY", "k"),
        ];
        let env = |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string());
        let text = std::fs::read_to_string(&written[1]).unwrap();
        let cfg = lv_config::Config::from_yaml(&text, &env).unwrap();
        assert!(cfg.production_problems().is_empty(), "{:?}", cfg.production_problems());
        // Running it again never replaces the secrets.
        assert!(init(&dir, &Secrets::generate()).unwrap_err().contains("never replaced"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
