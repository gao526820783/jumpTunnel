//! JumpServer REST API discovery of authorized assets and their system accounts.
//!
//! Ordinary users know their own JumpServer login and which server they want,
//! but not the asset's system account (e.g. `root`), which KoKo nevertheless
//! requires in the direct-login username `JS用户#资产账号#资产`.
//!
//! This module exchanges the user's password (plus MFA OTP when required) for a
//! short-lived Bearer token held only in memory, uses it to query the user's
//! permitted assets/accounts, and never persists credentials to disk.

use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSession {
    pub token: String,
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthStep {
    Done(AuthSession),
    NeedOtp { seed: String, otp_url: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct JsAssetKind {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct JsAsset {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub category: Option<JsAssetKind>,
    #[serde(default)]
    pub r#type: Option<JsAssetKind>,
    #[serde(default)]
    pub platform: Option<JsAssetKind>,
}

impl JsAsset {
    /// Database assets (MySQL/Redis/...) cannot be used as an SSH jump box,
    /// but their address/port is exactly what the tunnel's remote target needs.
    pub fn is_database(&self) -> bool {
        let db_category = self
            .category
            .as_ref()
            .is_some_and(|c| c.value.eq_ignore_ascii_case("database"));
        let db_type = self.r#type.as_ref().is_some_and(|t| {
            matches!(
                t.value.to_ascii_lowercase().as_str(),
                "mysql" | "mariadb" | "redis" | "postgresql" | "sqlserver" | "oracle" | "mongodb"
            )
        });
        db_category || db_type
    }

    /// KoKo's port forwarding opens an SSH client to the selected asset, so
    /// database/Redis assets can never serve as a jump box.
    pub fn is_ssh_host(&self) -> bool {
        !self.is_database()
    }

    /// Default TCP port for database assets, used to prefill `remote_port`
    /// when the asset is picked from the database list.
    pub fn db_port(&self) -> u16 {
        match self
            .r#type
            .as_ref()
            .map(|t| t.value.to_ascii_lowercase())
            .unwrap_or_default()
            .as_str()
        {
            "mysql" | "mariadb" => 3306,
            "redis" => 6379,
            "postgresql" => 5432,
            "sqlserver" => 1433,
            "oracle" => 1521,
            "mongodb" => 27017,
            _ => 3306,
        }
    }

    /// Label shown in asset pickers, e.g. `newdata (172.31.33.239 · Linux)`.
    pub fn picker_label(&self) -> String {
        let kind = self
            .r#type
            .as_ref()
            .map(|t| t.label.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                self.category
                    .as_ref()
                    .map(|c| c.label.trim().to_string())
                    .unwrap_or_default()
            });
        if kind.is_empty() {
            format!("{} ({})", self.name, self.address)
        } else {
            format!("{} ({}) · {}", self.name, self.address, kind)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct JsAccount {
    pub username: String,
    #[serde(default)]
    pub alias: String,
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| format!("创建 HTTP 客户端失败: {err}"))
}

fn absolute_url(base_url: &str, url: &str) -> String {
    if url.starts_with("http://") || url.starts_with("https://") {
        return url.to_string();
    }
    let sep = if url.starts_with('/') { "" } else { "/" };
    format!("{}{sep}{url}", base_url.trim_end_matches('/'))
}

/// Derives the JumpServer Web/API base URL from the KoKo SSH host.
/// `js.company.com:2222` -> `https://js.company.com`.
pub fn api_base_from_host(host: &str) -> String {
    let trimmed = host.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let host_port = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_only = host_port
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
        .map(|(host, _)| host)
        .unwrap_or(host_port);
    format!("https://{host_only}")
}

fn parse_auth_response(base_url: &str, body: &Value) -> Result<AuthStep, String> {
    if let Some(token) = body
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    {
        let user_id = body
            .get("user")
            .and_then(|user| user.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Ok(AuthStep::Done(AuthSession {
            token: token.to_string(),
            user_id,
        }));
    }
    if let (Some(seed), Some(otp_url)) = (
        body.get("seed").and_then(Value::as_str),
        body.get("otp_url").and_then(Value::as_str).or_else(|| {
            body.get("data")
                .and_then(|data| data.get("url"))
                .and_then(Value::as_str)
        }),
    ) {
        return Ok(AuthStep::NeedOtp {
            seed: seed.to_string(),
            otp_url: absolute_url(base_url, otp_url),
        });
    }
    if let Some(choices) = body
        .get("data")
        .and_then(|data| data.get("choices"))
        .and_then(Value::as_array)
    {
        let names = choices
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!(
            "该账号启用了多种 MFA 方式（{names}），请在登录终端完成认证"
        ));
    }
    let msg = body
        .get("msg")
        .or_else(|| body.get("error"))
        .or_else(|| body.get("detail"))
        .and_then(Value::as_str)
        .unwrap_or("登录响应中未返回 token");
    Err(format!("JumpServer 登录失败: {msg}"))
}

fn post_json(base_url: &str, path: &str, body: Value) -> Result<(u16, Value), String> {
    let client = http_client()?;
    let response = client
        .post(absolute_url(base_url, path))
        .json(&body)
        .send()
        .map_err(|err| format!("请求 JumpServer 失败: {err}"))?;
    let status = response.status().as_u16();
    let value: Value = response
        .json()
        .map_err(|err| format!("解析 JumpServer 响应失败: {err}"))?;
    Ok((status, value))
}

fn get_json(base_url: &str, path: &str, token: &str) -> Result<Value, String> {
    let client = http_client()?;
    let response = client
        .get(absolute_url(base_url, path))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .send()
        .map_err(|err| format!("请求 JumpServer 失败: {err}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().unwrap_or_default();
        let preview: String = text.chars().take(200).collect();
        return Err(format!("JumpServer API 返回 {status}: {preview}"));
    }
    response
        .json()
        .map_err(|err| format!("解析 JumpServer 响应失败: {err}"))
}

/// Step 1: authenticate with username + password. v4 uses `/authentication/tokens/`,
/// older versions use `/authentication/auth/`; fall back on 404.
pub fn login(base_url: &str, username: &str, password: &str) -> Result<AuthStep, String> {
    let payload = json!({ "username": username, "password": password });
    let (status, body) = post_json(base_url, "/api/v1/authentication/tokens/", payload.clone())?;
    let body = if status == 404 {
        post_json(base_url, "/api/v1/authentication/auth/", payload)?.1
    } else {
        body
    };
    parse_auth_response(base_url, &body)
}

/// Step 2 (only when MFA is enabled): submit the 6-digit OTP with the seed.
pub fn login_with_otp(
    base_url: &str,
    seed: &str,
    otp_url: &str,
    otp_code: &str,
) -> Result<AuthSession, String> {
    let (_, body) = post_json(
        base_url,
        otp_url,
        json!({ "seed": seed, "otp_code": otp_code.trim() }),
    )?;
    match parse_auth_response(base_url, &body)? {
        AuthStep::Done(session) => Ok(session),
        AuthStep::NeedOtp { .. } => Err("MFA 验证失败，请检查动态验证码".into()),
    }
}

fn resolve_user_id(
    session: &AuthSession,
    base_url: &str,
    username: &str,
) -> Result<String, String> {
    if let Some(id) = &session.user_id {
        return Ok(id.clone());
    }
    let query = format!("/api/v1/users/users/?username={username}");
    let body = get_json(base_url, &query, &session.token)?;
    body.get("results")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.get("username").and_then(Value::as_str) == Some(username))
        })
        .and_then(|item| item.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .ok_or_else(|| format!("JumpServer 中未找到用户「{username}」"))
}

fn parse_assets(body: &Value) -> Vec<JsAsset> {
    body.get("results")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<JsAsset>(item.clone()).ok())
                .filter(|asset| !asset.id.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Lists all assets the user is authorized to access.
pub fn list_assets(
    session: &AuthSession,
    base_url: &str,
    username: &str,
) -> Result<Vec<JsAsset>, String> {
    let uid = resolve_user_id(session, base_url, username)?;
    let body = get_json(
        base_url,
        &format!("/api/v1/perms/users/{uid}/assets/?limit=100"),
        &session.token,
    )?;
    Ok(parse_assets(&body))
}

/// Filters out interactive-only accounts (`@INPUT`/`@USER`) that KoKo refuses
/// for direct asset login (see `pkg/handler/server_ssh.go`).
pub fn usable_accounts(body: &Value) -> Vec<JsAccount> {
    body.get("permed_accounts")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<JsAccount>(item.clone()).ok())
                .filter(|account| {
                    !account.username.trim().is_empty()
                        && !matches!(account.username.as_str(), "@INPUT" | "@USER")
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Lists auto-login system accounts available for one asset.
pub fn list_accounts(
    session: &AuthSession,
    base_url: &str,
    username: &str,
    asset_id: &str,
) -> Result<Vec<JsAccount>, String> {
    let uid = resolve_user_id(session, base_url, username)?;
    let body = get_json(
        base_url,
        &format!("/api/v1/perms/users/{uid}/assets/{asset_id}/"),
        &session.token,
    )?;
    Ok(usable_accounts(&body))
}

/// Matches a user-entered asset IP / name / ID against discovered assets.
pub fn pick_asset(assets: &[JsAsset], query: &str) -> Result<JsAsset, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("请先选择或填写资产".into());
    }
    if let Some(asset) = assets
        .iter()
        .find(|a| a.id == q || a.address == q || a.name == q)
    {
        return Ok(asset.clone());
    }
    let partial: Vec<&JsAsset> = assets
        .iter()
        .filter(|a| a.address.contains(q) || a.name.contains(q))
        .collect();
    match partial.len() {
        0 => Err(format!(
            "未找到资产「{q}」，请点「登录并拉取资产」从列表选择"
        )),
        1 => Ok(partial[0].clone()),
        _ => Err(format!(
            "资产「{q}」匹配到 {} 台，请从下拉列表精确选择",
            partial.len()
        )),
    }
}

/// Picks an SSH-capable jump host. Database assets are skipped so that a
/// database sharing the same address as a Linux host (e.g. `masterSqlRead`
/// and `newdata` both at 172.31.33.239) never shadows the jump host.
pub fn pick_ssh_asset(assets: &[JsAsset], query: &str) -> Result<JsAsset, String> {
    let ssh: Vec<JsAsset> = assets.iter().filter(|a| a.is_ssh_host()).cloned().collect();
    match pick_asset(&ssh, query) {
        Ok(asset) => Ok(asset),
        Err(err) => {
            let q = query.trim();
            if let Some(db) = assets
                .iter()
                .find(|a| a.is_database() && (a.id == q || a.address == q || a.name == q))
            {
                Err(format!(
                    "资产「{}」是数据库资产，KoKo 的端口转发要求跳板资产本身支持 SSH，不能直接做隧道。请在「资产 IP/ID」改选一台 Linux/SSH 主机（如 newdata、taihu05、geili01），再把数据库地址填到「远端目标」。",
                    db.name
                ))
            } else {
                Err(err)
            }
        }
    }
}

/// Resolves a single usable system account when `target_user` is blank.
pub fn resolve_account(
    session: &AuthSession,
    base_url: &str,
    username: &str,
    asset_query: &str,
) -> Result<JsAccount, String> {
    let assets = list_assets(session, base_url, username)?;
    let asset = pick_asset(&assets, asset_query)?;
    let accounts = list_accounts(session, base_url, username, &asset.id)?;
    match accounts.len() {
        0 => Err(format!("资产「{}」没有可用的自动登录系统用户", asset.name)),
        1 => Ok(accounts.into_iter().next().expect("length checked")),
        _ => Err(format!(
            "资产「{}」有多个系统用户（{}），请在表单中选择",
            asset.name,
            accounts
                .iter()
                .map(|a| a.username.as_str())
                .collect::<Vec<_>>()
                .join("、")
        )),
    }
}

// ---------------------------------------------------------------------------
// Access Key (AK/SK) API: discover assets/accounts and mint one-shot SSH
// connection tokens so no JumpServer password or MFA is needed per tunnel.
// ---------------------------------------------------------------------------

use base64::Engine;
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

pub fn default_org_id() -> String {
    "00000000-0000-0000-0000-000000000002".into()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpServerApiConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub key_secret: String,
    #[serde(default = "default_org_id")]
    pub org_id: String,
}

impl JumpServerApiConfig {
    /// Accepts `jps.example.com` as `https://jps.example.com`, so users do not
    /// have to type the scheme (a missing scheme used to fail with `builder error`).
    pub fn normalized_base_url(&self) -> String {
        let raw = self.base_url.trim().trim_end_matches('/');
        if raw.is_empty() {
            return String::new();
        }
        if raw.starts_with("http://") || raw.starts_with("https://") {
            raw.to_string()
        } else {
            format!("https://{raw}")
        }
    }

    /// Blank organization ID falls back to JumpServer's default `DEFAULT` org.
    pub fn effective_org_id(&self) -> String {
        let org = self.org_id.trim();
        if org.is_empty() {
            default_org_id()
        } else {
            org.to_string()
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.normalized_base_url().is_empty()
            && !self.key_id.trim().is_empty()
            && !self.key_secret.trim().is_empty()
    }

    /// Extracts the KoKo SSH host from the web base URL (e.g.
    /// `https://js.example.com` -> `js.example.com`, `jps.example.com` -> `jps.example.com`).
    pub fn ssh_host(&self) -> Option<String> {
        let base = self.normalized_base_url();
        let rest = base
            .strip_prefix("https://")
            .or_else(|| base.strip_prefix("http://"))?;
        let host_port = rest.split('/').next()?;
        let host = host_port.rsplit_once(':').map_or(host_port, |(h, _)| h);
        if host.is_empty() {
            None
        } else {
            Some(host.to_string())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ConnectToken {
    pub id: String,
    pub value: String,
}

impl ConnectToken {
    pub fn ssh_username(&self) -> String {
        format!("JMS-{}", self.id)
    }
}

/// HTTP Signature header matching JumpServer's `drf-httpsig` scheme.
pub fn signature_header(
    key_id: &str,
    key_secret: &str,
    method: &str,
    path_and_query: &str,
    date: &str,
) -> String {
    let signing_string = format!(
        "(request-target): {} {}\naccept: application/json\ndate: {date}",
        method.to_ascii_lowercase(),
        path_and_query
    );
    let mut mac = HmacSha256::new_from_slice(key_secret.as_bytes())
        .expect("HMAC-SHA256 accepts keys of any length");
    mac.update(signing_string.as_bytes());
    let signature = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    format!(
        "Signature keyId=\"{key_id}\",algorithm=\"hmac-sha256\",headers=\"(request-target) accept date\",signature=\"{signature}\""
    )
}

/// RFC 1123 GMT date required by HTTP Signature, without pulling in chrono.
pub fn rfc1123_gmt(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let weekday =
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][((days + 4).rem_euclid(7)) as usize];
    let month_name = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][month - 1];
    format!(
        "{weekday}, {day:02} {month_name} {year:04} {:02}:{:02}:{:02} GMT",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar).
fn civil_from_days(days: i64) -> (i64, usize, u64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m as usize, d)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn api_request<T: DeserializeOwned>(
    api: &JumpServerApiConfig,
    method: &str,
    path: &str,
    query: &[(&str, &str)],
    body: Option<Value>,
) -> Result<T, String> {
    if !api.is_configured() {
        return Err("请先填写 JumpServer 访问密钥（站点地址、Access Key ID 与 Secret）".into());
    }
    let base = api.normalized_base_url();
    let qs = query
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let target = if qs.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{qs}")
    };
    let url = format!("{base}{target}");
    reqwest::Url::parse(&url).map_err(|err| format!("JumpServer 站点地址「{base}」无效: {err}"))?;
    let date = rfc1123_gmt(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    );
    let auth = signature_header(&api.key_id, &api.key_secret, method, &target, &date);
    let mut req = http_client()?
        .request(
            reqwest::Method::from_bytes(method.as_bytes())
                .map_err(|_| format!("不支持的 HTTP 方法: {method}"))?,
            url,
        )
        .header("Accept", "application/json")
        .header("Date", &date)
        .header("X-JMS-ORG", api.effective_org_id())
        .header("Authorization", auth);
    if body.is_some() {
        req = req.header("Content-Type", "application/json");
    }
    if let Some(payload) = body {
        req = req.json(&payload);
    }
    let response = req
        .send()
        .map_err(|err| format!("请求 JumpServer 失败: {err}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().unwrap_or_default();
        let preview: String = text.chars().take(300).collect();
        return Err(format!("JumpServer API 返回 {status}: {preview}"));
    }
    response
        .json::<T>()
        .map_err(|err| format!("解析 JumpServer 响应失败: {err}"))
}

/// Lists assets authorized for the Access Key's owner, including pagination.
pub fn list_assets_by_key(api: &JumpServerApiConfig) -> Result<Vec<JsAsset>, String> {
    let mut assets = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut offset = 0usize;
    loop {
        let page: Value = api_request(
            api,
            "GET",
            "/api/v1/perms/users/self/assets/",
            &[("limit", "100"), ("offset", &offset.to_string())],
            None,
        )?;
        let items = page
            .get("results")
            .and_then(Value::as_array)
            .or_else(|| page.as_array());
        let Some(items) = items else {
            return Err("JumpServer 资产列表响应格式异常".into());
        };
        let parsed = parse_assets(&page);
        for asset in parsed {
            if seen.insert(asset.id.clone()) {
                assets.push(asset);
            }
        }
        if items.is_empty() || page.get("next").and_then(Value::as_str).is_none() {
            break;
        }
        offset += items.len();
        if offset > 20_000 {
            break;
        }
    }
    Ok(assets)
}

/// Lists auto-login system accounts for one asset (via Access Key).
pub fn list_accounts_by_key(
    api: &JumpServerApiConfig,
    asset_id: &str,
) -> Result<Vec<JsAccount>, String> {
    let body: Value = api_request(
        api,
        "GET",
        &format!(
            "/api/v1/perms/users/self/assets/{}/",
            percent_encode(asset_id)
        ),
        &[],
        None,
    )?;
    Ok(usable_accounts(&body))
}

/// Mints a one-shot SSH connection token bound to an asset and system account.
/// KoKo accepts `JMS-<id>` as SSH username and `value` as password, bypassing
/// interactive password/MFA prompts while preserving JumpServer authorization.
pub fn create_connection_token(
    api: &JumpServerApiConfig,
    asset_id: &str,
    account_alias: &str,
) -> Result<ConnectToken, String> {
    api_request(
        api,
        "POST",
        "/api/v1/authentication/connection-token/",
        &[],
        Some(json!({
            "asset": asset_id,
            "account": account_alias,
            "protocol": "ssh",
            "connect_method": "ssh_client",
            "connect_options": {},
        })),
    )
}

/// Explicitly invalidates a connection token (404 means already expired).
pub fn expire_connection_token(api: &JumpServerApiConfig, token_id: &str) -> Result<(), String> {
    match api_request::<Value>(
        api,
        "PATCH",
        &format!(
            "/api/v1/authentication/connection-token/{}/expire/",
            percent_encode(token_id)
        ),
        &[],
        None,
    ) {
        Ok(_) => Ok(()),
        Err(err) if err.contains("404") => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_base_from_host_strips_scheme_and_koko_port() {
        assert_eq!(
            api_base_from_host("js.company.com"),
            "https://js.company.com"
        );
        assert_eq!(
            api_base_from_host("js.company.com:2222"),
            "https://js.company.com"
        );
        assert_eq!(
            api_base_from_host("https://js.company.com:2222/"),
            "https://js.company.com"
        );
        assert_eq!(api_base_from_host("http://10.0.0.10"), "https://10.0.0.10");
    }

    #[test]
    fn parse_auth_response_handles_token_and_mfa_seed() {
        let ok = json!({
            "token": "abc123",
            "keyword": "Bearer",
            "user": { "id": "u-1", "username": "alice" }
        });
        assert_eq!(
            parse_auth_response("https://js.company.com", &ok).unwrap(),
            AuthStep::Done(AuthSession {
                token: "abc123".into(),
                user_id: Some("u-1".into()),
            })
        );

        let mfa = json!({
            "code": 101,
            "msg": "请携带seed值, 进行MFA二次认证",
            "otp_url": "/api/v1/users/otp/auth/",
            "seed": "seed-xyz"
        });
        assert_eq!(
            parse_auth_response("https://js.company.com", &mfa).unwrap(),
            AuthStep::NeedOtp {
                seed: "seed-xyz".into(),
                otp_url: "https://js.company.com/api/v1/users/otp/auth/".into(),
            }
        );
    }

    #[test]
    fn parse_auth_response_reports_mfa_choices_and_errors() {
        let choices = json!({ "data": { "choices": ["otp", "sms"] } });
        assert!(
            parse_auth_response("https://js.company.com", &choices)
                .unwrap_err()
                .contains("多种 MFA")
        );

        let bad = json!({ "msg": "用户名或密码错误" });
        assert!(
            parse_auth_response("https://js.company.com", &bad)
                .unwrap_err()
                .contains("用户名或密码错误")
        );
    }

    #[test]
    fn end_to_end_login_mfa_and_account_discovery_against_local_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let handle = thread::spawn(move || {
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let authorized = req.to_lowercase().contains("authorization: bearer tok");
                let (status, body) = match (method, path) {
                    ("POST", "/api/v1/authentication/tokens/") => (
                        "404 Not Found",
                        r#"{"detail":"Not Found"}"#.to_string(),
                    ),
                    ("POST", "/api/v1/authentication/auth/") => (
                        "200 OK",
                        r#"{"code":101,"seed":"seed-1","otp_url":"/api/v1/users/otp/auth/"}"#
                            .to_string(),
                    ),
                    ("POST", "/api/v1/users/otp/auth/") => (
                        "200 OK",
                        r#"{"token":"tok","user":{"id":"u1","username":"alice"}}"#.to_string(),
                    ),
                    ("GET", "/api/v1/perms/users/u1/assets/?limit=100") if authorized => (
                        "200 OK",
                        r#"{"results":[{"id":"uuid-1","name":"prod-db","address":"10.0.0.5"}]}"#
                            .to_string(),
                    ),
                    ("GET", "/api/v1/perms/users/u1/assets/uuid-1/") if authorized => (
                        "200 OK",
                        r#"{"permed_accounts":[{"username":"root","alias":"root"},{"username":"@INPUT","alias":"输入"}]}"#
                            .to_string(),
                    ),
                    _ => ("403 Forbidden", r#"{"detail":"unexpected"}"#.to_string()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let step = login(&base, "alice", "secret").unwrap();
        let AuthStep::NeedOtp { seed, otp_url } = step else {
            panic!("expected MFA step");
        };
        assert_eq!(seed, "seed-1");
        let session = login_with_otp(&base, &seed, &otp_url, "123456").unwrap();
        assert_eq!(session.token, "tok");
        assert_eq!(session.user_id.as_deref(), Some("u1"));

        let assets = list_assets(&session, &base, "alice").unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].address, "10.0.0.5");
        let account = resolve_account(&session, &base, "alice", "10.0.0.5").unwrap();
        assert_eq!(account.username, "root");
        handle.join().unwrap();
    }

    #[test]
    fn detects_database_assets_that_cannot_serve_as_ssh_jump() {
        let body = json!({
            "results": [
                { "id": "db-1", "name": "aliMysql", "address": "rds.example.com",
                  "category": { "value": "database", "label": "Database" },
                  "type": { "value": "mysql", "label": "MySQL" },
                  "platform": { "name": "MySQL" } },
                { "id": "host-1", "name": "newdata", "address": "10.0.0.5",
                  "category": { "value": "host", "label": "Host" },
                  "type": { "value": "linux", "label": "Linux" },
                  "platform": { "name": "Linux" } },
                { "id": "legacy-1", "name": "old", "address": "10.0.0.6" }
            ]
        });
        let assets = parse_assets(&body);
        assert!(assets[0].is_database());
        assert!(!assets[0].is_ssh_host());
        assert_eq!(assets[0].db_port(), 3306);
        assert!(assets[0].picker_label().contains("MySQL"));
        assert!(!assets[1].is_database());
        assert!(assets[1].is_ssh_host());
        assert!(assets[2].is_ssh_host());
        assert!(!assets[2].is_database());
    }

    #[test]
    fn pick_ssh_asset_skips_database_with_same_address() {
        let body = json!({
            "results": [
                { "id": "db-1", "name": "masterSqlRead", "address": "172.31.33.239",
                  "category": { "value": "database", "label": "Database" },
                  "type": { "value": "mysql", "label": "MySQL" } },
                { "id": "host-1", "name": "newdata", "address": "172.31.33.239",
                  "category": { "value": "host", "label": "Host" },
                  "type": { "value": "linux", "label": "Linux" } }
            ]
        });
        let assets = parse_assets(&body);
        let picked = pick_ssh_asset(&assets, "172.31.33.239").unwrap();
        assert_eq!(picked.name, "newdata");
        let err = pick_ssh_asset(&assets, "masterSqlRead").unwrap_err();
        assert!(err.contains("数据库资产"), "unexpected error: {err}");
    }

    #[test]
    fn parse_assets_and_usable_accounts() {
        let body = json!({
            "results": [
                { "id": "uuid-1", "name": "prod-db", "address": "10.0.0.5" },
                { "id": "uuid-2", "name": "test-db", "address": "10.0.0.6" }
            ]
        });
        let assets = parse_assets(&body);
        assert_eq!(assets.len(), 2);
        assert_eq!(pick_asset(&assets, "10.0.0.5").unwrap().id, "uuid-1");
        assert_eq!(pick_asset(&assets, "prod-db").unwrap().id, "uuid-1");
        assert_eq!(pick_asset(&assets, "uuid-2").unwrap().name, "test-db");
        assert!(pick_asset(&assets, "10.0").is_err());

        let detail = json!({
            "permed_accounts": [
                { "username": "root", "alias": "root" },
                { "username": "@INPUT", "alias": "输入用户名" },
                { "username": "@USER", "alias": "自定义用户" }
            ]
        });
        let accounts = usable_accounts(&detail);
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].username, "root");
    }

    #[test]
    fn api_config_derives_ssh_host_from_web_url() {
        let api = JumpServerApiConfig {
            base_url: "https://js.company.com:8443/".into(),
            ..Default::default()
        };
        assert_eq!(api.ssh_host().as_deref(), Some("js.company.com"));
        assert_eq!(
            api.normalized_base_url(),
            "https://js.company.com:8443".to_string()
        );
        assert!(JumpServerApiConfig::default().ssh_host().is_none());

        let schemeless = JumpServerApiConfig {
            base_url: "  jps.bms16.com/  ".into(),
            org_id: "".into(),
            ..Default::default()
        };
        assert_eq!(schemeless.normalized_base_url(), "https://jps.bms16.com");
        assert_eq!(schemeless.ssh_host().as_deref(), Some("jps.bms16.com"));
        assert_eq!(schemeless.effective_org_id(), default_org_id());
        assert!(!schemeless.is_configured());
        let mut ready = schemeless;
        ready.key_id = "ak-1".into();
        ready.key_secret = "sk-1".into();
        assert!(ready.is_configured());
    }

    #[test]
    fn api_request_uses_default_org_id_when_blank() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req.to_lowercase()
                    .contains(&format!("x-jms-org: {}", default_org_id())),
                "missing default org header: {req}"
            );
            let body = r#"{"results":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let api = JumpServerApiConfig {
            base_url: format!("http://{addr}"),
            key_id: "ak-1".into(),
            key_secret: "sk-1".into(),
            org_id: "".into(),
        };
        assert!(list_accounts_by_key(&api, "asset-1").unwrap().is_empty());
        handle.join().unwrap();
    }

    #[test]
    fn signature_header_matches_httpsig_vector() {
        let header = signature_header(
            "Test",
            "test-secret",
            "GET",
            "/api/v1/users/users/?username=alice",
            "Thu, 01 Jan 1970 00:00:00 GMT",
        );
        assert_eq!(
            header,
            "Signature keyId=\"Test\",algorithm=\"hmac-sha256\",headers=\"(request-target) accept date\",signature=\"ZhCNmMRhOYAxJL+TqY0XZtHMhWXVtbAKsCniES3IFes=\""
        );
    }

    #[test]
    fn rfc1123_gmt_formats_epoch_and_modern_date() {
        assert_eq!(rfc1123_gmt(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(rfc1123_gmt(1_700_000_000), "Tue, 14 Nov 2023 22:13:20 GMT");
    }

    #[test]
    fn percent_encodes_query_values() {
        assert_eq!(
            percent_encode("zhangsan@company.com"),
            "zhangsan%40company.com"
        );
        assert_eq!(percent_encode("a b/c+d"), "a%20b%2Fc%2Bd");
        assert_eq!(percent_encode("A-z_0.9~"), "A-z_0.9~");
    }

    #[test]
    fn access_key_discovers_assets_and_mints_connection_token() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let handle = thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 8192];
                let mut n = stream.read(&mut buf).unwrap();
                while !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    let more = stream.read(&mut buf[n..]).unwrap();
                    if more == 0 {
                        break;
                    }
                    n += more;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                seen_clone.lock().unwrap().push(format!("{method} {path}"));
                assert!(
                    req.to_lowercase()
                        .contains("authorization: signature keyid=\"ak-1\"")
                );
                assert!(req.to_lowercase().contains("x-jms-org: org-1"));

                let (status, body) = match (method.as_str(), path.as_str()) {
                    ("GET", "/api/v1/perms/users/self/assets/?limit=100&offset=0") => (
                        "200 OK",
                        r#"{"results":[{"id":"uuid-1","name":"prod-db","address":"10.0.0.5"}],"next":null}"#,
                    ),
                    ("GET", "/api/v1/perms/users/self/assets/uuid-1/") => (
                        "200 OK",
                        r#"{"permed_accounts":[{"username":"root","alias":"root"},{"username":"@INPUT","alias":"input"}]}"#,
                    ),
                    ("POST", "/api/v1/authentication/connection-token/") => {
                        ("201 Created", r#"{"id":"tok-id-1","value":"tok-secret-1"}"#)
                    }
                    ("PATCH", "/api/v1/authentication/connection-token/tok-id-1/expire/") => {
                        ("200 OK", r#"{"detail":"ok"}"#)
                    }
                    other => panic!("unexpected request: {other:?}"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let api = JumpServerApiConfig {
            base_url: format!("http://{addr}"),
            key_id: "ak-1".into(),
            key_secret: "sk-1".into(),
            org_id: "org-1".into(),
        };
        let assets = list_assets_by_key(&api).unwrap();
        assert_eq!(assets.len(), 1);
        let asset = pick_asset(&assets, "10.0.0.5").unwrap();
        assert_eq!(asset.id, "uuid-1");
        let accounts = list_accounts_by_key(&api, &asset.id).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].alias, "root");
        let token = create_connection_token(&api, &asset.id, &accounts[0].alias).unwrap();
        assert_eq!(token.ssh_username(), "JMS-tok-id-1");
        assert_eq!(token.value, "tok-secret-1");
        expire_connection_token(&api, &token.id).unwrap();
        handle.join().unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "GET /api/v1/perms/users/self/assets/?limit=100&offset=0",
                "GET /api/v1/perms/users/self/assets/uuid-1/",
                "POST /api/v1/authentication/connection-token/",
                "PATCH /api/v1/authentication/connection-token/tok-id-1/expire/",
            ]
        );
    }
}
