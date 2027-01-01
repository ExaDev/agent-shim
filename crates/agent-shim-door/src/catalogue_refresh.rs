//! Fetches a provider's model list and stores it: the one refresh behind the door's keeper and `agent-shim provider models --refresh`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_shim_core::codex_core::auth::CodexCredentials;
use agent_shim_core::codex_core::translate::{CodexLogin, resolve_codex_config};
use agent_shim_core::credentials::CredentialResolution;
use agent_shim_core::headroom::encode_uri_component;
use agent_shim_core::launcher_core::catalogue::{
    CATALOGUE_REFRESH_TIMEOUT_MS, CatalogueCache, CatalogueFetchError, catalogue_binding_path,
    catalogue_cache_path, catalogue_settings_fingerprint, catalogue_settings_path,
    catalogue_settings_text, parse_catalogue_body,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::providers::read_provider;
use agent_shim_host::{absolute, parse_url};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::codex::{CodexLogins, codex_home};
use crate::keepers::{
    CatalogueFetch, CatalogueOwner, NowMsFn, catalogue_credential_fingerprint, fetch_catalogue,
};
use crate::provider_route::{
    AsyncCredentialPort, DoorConfigFs, SharedCredentialResolver, parse_credential_block,
};
use crate::state::{DoorFs, read_front_door_codex_record, read_front_door_state};

const HTTP_OK: u16 = 200;
const HTTP_REDIRECTION_START: u16 = 300;
const HTTP_UNAUTHORIZED: u16 = 401;
const HTTP_FORBIDDEN: u16 = 403;

/// How long `codex --version` may take.
const CODEX_VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// What [`refresh_provider_catalogue`] runs on.
pub struct RefreshCatalogueDeps {
    pub paths: LayoutPaths,
    pub fs: Arc<dyn DoorFs>,
    /// The door the list is stored for. A refresh stores nothing once another door serves.
    pub owner: Option<CatalogueOwner>,
    pub fetch: Arc<dyn CatalogueFetch>,
    pub cred_port: Arc<dyn AsyncCredentialPort>,
    pub resolver: Arc<SharedCredentialResolver>,
    /// The environment credentials, the Codex home and the `codex` command are looked up in.
    pub env: BTreeMap<String, String>,
    pub home: PathBuf,
    pub codex_logins: CodexLogins,
    pub now_ms: NowMsFn,
}

fn failed(message: impl fmt::Display) -> CatalogueFetchError {
    CatalogueFetchError {
        message: message.to_string(),
        redirected: false,
        unauthorised: false,
    }
}

fn unauthorised(message: impl fmt::Display) -> CatalogueFetchError {
    CatalogueFetchError {
        unauthorised: true,
        ..failed(message)
    }
}

impl RefreshCatalogueDeps {
    fn owner_key(&self) -> Option<(u32, &str)> {
        self.owner
            .as_ref()
            .map(|owner| (owner.pid, owner.generation.as_str()))
    }

    /// Refuses once the door the refresh began for is no longer the one serving.
    fn assert_owner(&self) -> Result<(), CatalogueFetchError> {
        let Some(owner) = &self.owner else {
            return Ok(());
        };
        let state = read_front_door_state(
            self.fs.as_ref(),
            Path::new(&self.paths.frontdoor_state_file),
            false,
        )
        .map_err(failed)?;
        let record = read_front_door_codex_record(
            self.fs.as_ref(),
            Path::new(&self.paths.frontdoor_dir),
            owner.pid,
            false,
        )
        .map_err(failed)?;
        if state.and_then(|state| state.supervisor_pid) == Some(owner.pid)
            && record.is_some_and(|record| record.generation == owner.generation)
        {
            return Ok(());
        }
        Err(failed("front door changed during catalogue refresh"))
    }

    fn write(&self, file: &str, text: &str) -> Result<(), CatalogueFetchError> {
        self.assert_owner()?;
        self.fs
            .write_file_private(Path::new(file), text)
            .map_err(failed)
    }
}

/// The version of the `codex` command on the path of `env`.
async fn codex_cli_version(env: &BTreeMap<String, String>) -> Option<String> {
    let run = Command::new("codex")
        .arg("--version")
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(CODEX_VERSION_TIMEOUT, run)
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let rest = text.strip_prefix("codex-cli")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    rest.split_whitespace().next().map(str::to_owned)
}

/// Fetches `name`'s catalogue with its own credential and stores it, returning what was stored. A refresh that fails before it has a list leaves the stored one in place.
///
/// # Errors
///
/// Returns [`CatalogueFetchError`] when the provider is missing or asks for no catalogue, has no usable credential or answers no list, when the serving door or the Codex login changed meanwhile, or when a file cannot be read or written.
pub async fn refresh_provider_catalogue(
    name: &str,
    deps: &RefreshCatalogueDeps,
) -> Result<CatalogueCache, CatalogueFetchError> {
    let cfg_fs = DoorConfigFs(Arc::clone(&deps.fs));
    let provider = read_provider(&cfg_fs, &deps.paths, name, &|u| parse_url(u))
        .map_err(failed)?
        .ok_or_else(|| failed(format!("no provider named \"{name}\"")))?;
    match provider.get("kind").and_then(Value::as_str) {
        Some("codex") => refresh_codex(name, &provider, deps).await,
        None | Some("http") => refresh_http(name, &provider, deps).await,
        Some(_) => Err(no_catalogue(name)),
    }
}

fn no_catalogue(name: &str) -> CatalogueFetchError {
    failed(format!(
        "provider \"{name}\" has no catalogue configured: set one with `agent-shim provider set {name} --catalogue-tier <tier>`"
    ))
}

async fn refresh_codex(
    name: &str,
    provider: &Value,
    deps: &RefreshCatalogueDeps,
) -> Result<CatalogueCache, CatalogueFetchError> {
    let cli = resolve_codex_config(provider.get("codex")).login == CodexLogin::CodexCli;
    let (auth, source) = if cli {
        let file = codex_home(&deps.env, &deps.home).join("auth.json");
        (
            &deps.codex_logins.codex_cli,
            absolute(&file.to_string_lossy()),
        )
    } else {
        (
            &deps.codex_logins.chatgpt_sign_in,
            deps.paths.chatgpt_sign_in_file.clone(),
        )
    };
    let revision_now = || deps.fs.revision(Path::new(&source)).map_err(failed);

    let url = if cli {
        let version = codex_cli_version(&deps.env)
            .await
            .ok_or_else(|| failed("Codex CLI version is unavailable"))?;
        format!(
            "https://chatgpt.com/backend-api/codex/models?client_version={}",
            encode_uri_component(&version)
        )
    } else {
        "https://api.openai.com/v1/models".to_owned()
    };
    let headers = |credential: &CodexCredentials| {
        let mut headers = BTreeMap::from([(
            "authorization".to_owned(),
            format!("Bearer {}", credential.access_token),
        )]);
        if cli {
            if let Some(account) = &credential.account_id {
                headers.insert("chatgpt-account-id".to_owned(), account.clone());
            }
            headers.insert("originator".to_owned(), "codex_cli_rs".to_owned());
        }
        headers
    };

    let mut credential = auth.current().await.map_err(failed)?;
    let mut revision = revision_now()?;
    let mut response = deps
        .fetch
        .get_json(&url, headers(&credential), CATALOGUE_REFRESH_TIMEOUT_MS)
        .await
        .map_err(failed)?;
    if response.status == HTTP_UNAUTHORIZED {
        credential = auth
            .refresh(&credential.access_token)
            .await
            .map_err(unauthorised)?;
        revision = revision_now()?;
        response = deps
            .fetch
            .get_json(&url, headers(&credential), CATALOGUE_REFRESH_TIMEOUT_MS)
            .await
            .map_err(failed)?;
    }
    if !(HTTP_OK..HTTP_REDIRECTION_START).contains(&response.status) {
        return Err(CatalogueFetchError {
            unauthorised: matches!(response.status, HTTP_UNAUTHORIZED | HTTP_FORBIDDEN),
            ..failed(format!(
                "Codex model catalogue returned HTTP {}",
                response.status
            ))
        });
    }
    if !response.body.get("models").is_some_and(Value::is_array) {
        return Err(failed(
            "invalid Codex model catalogue: models must be an array",
        ));
    }

    let fingerprint_of = |credential: &CodexCredentials| {
        catalogue_credential_fingerprint(
            cli,
            &credential.access_token,
            credential.account_id.as_deref(),
        )
    };
    let fingerprint = fingerprint_of(&credential);
    if fingerprint_of(&auth.current().await.map_err(failed)?) != fingerprint {
        return Err(failed("Codex account changed during catalogue refresh"));
    }
    let cache = CatalogueCache {
        fetched_at: (deps.now_ms)(),
        url,
        models: parse_catalogue_body(&response.body),
        credential_fingerprint: Some(fingerprint.clone()),
        supervisor_pid: deps.owner.as_ref().map(|owner| owner.pid),
    };

    let revision = revision.ok_or_else(|| failed("Codex login revision is unavailable"))?;
    let assert_login = || {
        if revision_now()?.as_ref() == Some(&revision) {
            Ok(())
        } else {
            Err(failed("Codex login changed during catalogue refresh"))
        }
    };
    let binding = json!({ "fingerprint": fingerprint, "source": source, "revision": revision });
    let (directory, owner) = (&deps.paths.catalogue_dir, deps.owner_key());
    assert_login()?;
    deps.write(
        &catalogue_binding_path(directory, name, owner),
        &binding.to_string(),
    )?;
    assert_login()?;
    deps.write(
        &catalogue_cache_path(directory, name, owner),
        &cache.to_json().to_string(),
    )?;
    Ok(cache)
}

async fn refresh_http(
    name: &str,
    provider: &Value,
    deps: &RefreshCatalogueDeps,
) -> Result<CatalogueCache, CatalogueFetchError> {
    let (Some(base_url), Some(catalogue)) = (
        provider.get("baseUrl").and_then(Value::as_str),
        provider.get("catalogue"),
    ) else {
        return Err(no_catalogue(name));
    };
    let block = provider
        .get("credential")
        .ok_or_else(|| failed(format!("provider \"{name}\" has no credential block")))?;
    let parsed = parse_credential_block(block).ok_or_else(|| {
        failed(format!(
            "provider \"{name}\" has an invalid credential block"
        ))
    })?;
    let resolution = deps
        .resolver
        .resolve(
            block,
            parsed,
            deps.env.clone(),
            Arc::clone(&deps.cred_port),
            format!("provider {name}"),
        )
        .await;
    let credential = match resolution {
        CredentialResolution::Resolved(credential) => credential,
        CredentialResolution::Unavailable { message, .. } => return Err(unauthorised(message)),
    };
    let cache = fetch_catalogue(
        base_url,
        catalogue.get("url").and_then(Value::as_str),
        credential.target,
        &credential.token,
        deps.fetch.as_ref(),
        deps.now_ms.as_ref(),
    )
    .await?;

    // The digest goes first and comes back last, so whatever stops the refresh in between leaves a list with no digest, which no reader uses, never an earlier digest over a list fetched under other settings.
    let directory = &deps.paths.catalogue_dir;
    let settings = catalogue_settings_path(directory, name);
    deps.assert_owner()?;
    deps.fs
        .remove_recursive(Path::new(&settings))
        .map_err(failed)?;
    deps.write(
        &catalogue_cache_path(directory, name, None),
        &cache.to_json().to_string(),
    )?;
    deps.write(
        &settings,
        &catalogue_settings_text(&catalogue_settings_fingerprint(provider), cache.fetched_at),
    )?;
    Ok(cache)
}
