use crate::{Config, Provider};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const ISSUER: &str = "https://auth.x.ai";
pub fn env_text(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}
pub fn endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow::anyhow!("Invalid endpoint URL"))?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https" || (url.scheme() == "http" && local)),
        "Use HTTPS or a loopback HTTP endpoint without credentials, query or fragment"
    );
    Ok(url)
}
fn expand(path: PathBuf) -> PathBuf {
    if let (Ok(rest), Some(home)) = (path.strip_prefix("~"), dirs::home_dir()) {
        home.join(rest)
    } else {
        path
    }
}
fn jwt_expiry(token: &str) -> Option<f64> {
    let payload = token.split('.').nth(1)?.trim_end_matches('=');
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    number(&claims["exp"])
}
fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|x| x.is_finite())
}
fn expiration(v: &Value) -> Result<Option<f64>> {
    if v.is_null() || v == "" {
        return Ok(None);
    }
    number(v)
        .or_else(|| {
            Some(
                DateTime::parse_from_rfc3339(v.as_str()?)
                    .ok()?
                    .timestamp_millis() as f64
                    / 1000.0,
            )
        })
        .map(Some)
        .context("Invalid Grok expires_at")
}
fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").trim().to_owned()
}
fn read_cache(path: &Path) -> Result<Value> {
    let file = fs::File::open(path).context(
        "Cannot open OAuth cache. Check the auth path and sign in with the provider CLI",
    )?;
    let data: Value =
        serde_json::from_reader(file).map_err(|_| anyhow::anyhow!("Invalid OAuth cache JSON"))?;
    ensure!(data.is_object(), "Expected an OAuth cache object");
    Ok(data)
}
type Stamp = Option<(SystemTime, u64)>;
fn stamp(path: &Path) -> Stamp {
    let m = fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}
#[derive(Clone)]
pub struct Tokens {
    pub access: String,
    pub account: String,
    refresh: String,
    expiry: Option<f64>,
    source_env: bool,
    entry: Option<String>,
    field: &'static str,
}
pub struct Auth {
    grok: bool,
    prefix: &'static str,
    path: PathBuf,
    client_id: String,
    refresh_url: Url,
    persist_refresh: bool,
    cached: Option<Tokens>,
    stamp: Stamp,
}
impl Auth {
    pub fn new(cfg: &Config) -> Result<Self> {
        let grok = cfg.provider == Provider::Grok;
        let (prefix, id, url, dir) = if grok {
            (
                "GROK_OAUTH",
                "b1a00492-073a-47ea-816f-4c329264a828",
                "https://auth.x.ai/oauth2/token",
                ".grok",
            )
        } else {
            (
                "CODEX_OAUTH",
                "app_EMoamEEZ73f0CkXaXp7hrann",
                "https://auth.openai.com/oauth/token",
                ".codex",
            )
        };
        let path = cfg
            .auth_path
            .clone()
            .or_else(|| env_text(&format!("{prefix}_AUTH_JSON")).map(PathBuf::from))
            .or_else(|| {
                if grok {
                    env_text("GROK_HOME").map(|v| PathBuf::from(v).join("auth.json"))
                } else {
                    None
                }
            })
            .or_else(|| dirs::home_dir().map(|p| p.join(dir).join("auth.json")))
            .context("Set an OAuth cache path")?;
        let client_id = env_text(&format!("{prefix}_CLIENT_ID")).unwrap_or_else(|| id.into());
        let refresh_url = endpoint(
            &cfg.refresh_url
                .clone()
                .or_else(|| env_text(&format!("{prefix}_REFRESH_URL")))
                .unwrap_or_else(|| url.into()),
        )?;
        Ok(Self {
            grok,
            prefix,
            path: expand(path),
            client_id,
            refresh_url,
            persist_refresh: !cfg.memory_only_refresh,
            cached: None,
            stamp: None,
        })
    }
    fn select(&self, data: &Value) -> Result<Option<String>> {
        if !self.grok {
            ensure!(
                data["auth_mode"].is_null() || data["auth_mode"] == "chatgpt",
                "Expected ChatGPT login"
            );
            return Ok(data["tokens"].is_object().then(|| "tokens".into()));
        }
        let mode_ok = |v: &Value| {
            v["auth_mode"].is_null()
                || matches!(v["auth_mode"].as_str(), Some("oauth" | "oidc" | "oauth2"))
        };
        ensure!(mode_ok(data), "Expected Grok OAuth login");
        let scope = format!("{ISSUER}::{}", self.client_id);
        let key = if data.get(&scope).is_some() {
            Some(scope)
        } else if data["tokens"].is_object() {
            Some("tokens".into())
        } else {
            None
        };
        let entry = key.as_ref().map(|k| &data[k]).unwrap_or(data);
        ensure!(
            entry.is_object()
                && mode_ok(entry)
                && entry.get("oidc_issuer").is_none_or(|v| v == ISSUER)
                && entry
                    .get("oidc_client_id")
                    .is_none_or(|v| v == self.client_id.as_str()),
            "Unrecognized Grok OAuth account or issuer"
        );
        Ok(key)
    }
    fn load(&self) -> Result<Tokens> {
        let var = |key: &str| env_text(&format!("{}_{key}", self.prefix));
        if let Some(access) = var("ACCESS_TOKEN") {
            let expires = if self.grok {
                expiration(&json!(var("EXPIRES_AT")))?
            } else {
                None
            };
            return Ok(Tokens {
                expiry: expires.or_else(|| jwt_expiry(&access)),
                access,
                account: var("ACCOUNT_ID").unwrap_or_default(),
                refresh: var("REFRESH_TOKEN").unwrap_or_default(),
                source_env: true,
                entry: None,
                field: "access_token",
            });
        }
        let data = read_cache(&self.path)?;
        let key = self.select(&data)?;
        let entry = key.as_ref().map(|k| &data[k]).unwrap_or(&data);
        let field = if self.grok && entry.get("key").is_some() {
            "key"
        } else {
            "access_token"
        };
        let access = text(entry, field);
        ensure!(!access.is_empty(), "OAuth cache has no access token");
        let expires = if self.grok {
            expiration(&entry["expires_at"])?
        } else {
            None
        };
        Ok(Tokens {
            expiry: expires.or_else(|| jwt_expiry(&access)),
            access,
            account: text(entry, "account_id"),
            refresh: text(entry, "refresh_token"),
            source_env: false,
            entry: key,
            field,
        })
    }
    pub async fn tokens(&mut self, http: &Client, rejected: Option<&str>) -> Result<Tokens> {
        if self
            .cached
            .as_ref()
            .is_none_or(|old| !old.source_env && self.stamp != stamp(&self.path))
        {
            self.cached = Some(self.load()?);
            self.stamp = stamp(&self.path);
        }
        let old = self.cached.as_ref().unwrap().clone();
        let now = Utc::now().timestamp_millis() as f64 / 1000.0;
        let skew = if self.grok && old.refresh.is_empty() {
            0.0
        } else {
            300.0
        };
        if rejected != Some(&old.access) && !old.expiry.is_some_and(|e| e <= now + skew) {
            return Ok(old);
        }
        ensure!(
            !old.refresh.is_empty(),
            "OAuth refresh token is unavailable. Sign in again"
        );
        let refresh = http
            .post(self.refresh_url.clone())
            .timeout(Duration::from_secs(15));
        let mut payload = json!({"grant_type":"refresh_token","client_id":self.client_id,"refresh_token":old.refresh});
        let builder = if self.grok {
            refresh.form(&payload)
        } else {
            payload["scope"] = json!("openid profile email offline_access");
            refresh.json(&payload)
        };
        let response = builder
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("OAuth refresh transport failed"))?;
        ensure!(
            response.status() == 200,
            "OAuth refresh failed (HTTP {})",
            response.status().as_u16()
        );
        let data: Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("Invalid OAuth refresh JSON"))?;
        let access = text(&data, "access_token");
        ensure!(!access.is_empty(), "Invalid refreshed access token");
        if let Some(t) = data.get("token_type") {
            ensure!(
                t.as_str().is_some_and(|v| v.eq_ignore_ascii_case("bearer")),
                "Unsupported token type"
            );
        }
        let mut new = old.clone();
        if data.get("refresh_token").is_some() {
            new.refresh = text(&data, "refresh_token");
            ensure!(!new.refresh.is_empty(), "Invalid rotated refresh token");
        }
        if !self.grok && data.get("account_id").is_some() {
            new.account = text(&data, "account_id");
        }
        new.expiry = jwt_expiry(&access);
        if self.grok
            && let Some(lifetime) = data.get("expires_in")
        {
            let dt = number(lifetime)
                .filter(|x| *x > 0.0)
                .context("Invalid token lifetime")?;
            new.expiry = Some(now + dt);
        }
        new.access = access;
        self.cached = Some(new.clone());
        if self.persist_refresh && !old.source_env {
            self.persist(&old, &new, &data)?;
            self.stamp = stamp(&self.path);
        }
        Ok(new)
    }
    fn persist(&self, old: &Tokens, new: &Tokens, reply: &Value) -> Result<()> {
        ensure!(
            !self.path.symlink_metadata()?.is_symlink(),
            "Refusing to replace a symlinked OAuth cache"
        );
        let mut data = read_cache(&self.path)?;
        ensure!(
            self.select(&data)? == old.entry,
            "OAuth cache account changed during refresh"
        );
        let entry = match &old.entry {
            Some(k) => &mut data[k],
            None => &mut data,
        };
        if text(entry, old.field) != old.access || text(entry, "refresh_token") != old.refresh {
            bail!("OAuth cache changed during refresh");
        }
        entry[old.field] = json!(new.access);
        entry["refresh_token"] = json!(new.refresh);
        if !text(reply, "id_token").is_empty() {
            entry["id_token"] = reply["id_token"].clone();
        }
        let now = Utc::now().to_rfc3339();
        if self.grok {
            entry["create_time"] = json!(now);
            if let Some(t) = new.expiry {
                let date = DateTime::from_timestamp_millis((t * 1000.0) as i64)
                    .context("Token expiry out of range")?;
                entry["expires_at"] = json!(date.to_rfc3339());
            } else {
                entry.as_object_mut().unwrap().remove("expires_at");
            }
        } else {
            if !new.account.is_empty() {
                entry["account_id"] = json!(new.account);
            }
            data["last_refresh"] = json!(now);
        }
        let mut tmp =
            tempfile::NamedTempFile::new_in(self.path.parent().unwrap_or(Path::new(".")))?;
        serde_json::to_writer_pretty(&mut tmp, &data)?;
        writeln!(tmp)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path)
            .context("Cannot atomically save rotated credentials")?;
        Ok(())
    }
}
