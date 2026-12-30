mod config;
mod auth;
mod comfy;
mod llm;

#[cfg(feature = "dashboard")]
use axum::http::Uri;
use axum::{
    routing::{get, post},
    Router,
    response::{IntoResponse, Response},
    http::{StatusCode, header},
    body::Body,
    extract::State,
    Json,
};
use clap::Parser;
#[cfg(feature = "dashboard")]
use rust_embed::RustEmbed;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tower_http::cors::{Any, CorsLayer};
use tracing::info;

use crate::config::Config;

#[derive(clap::ValueEnum, Clone, Debug)]
enum LogLevel {
    Info,
    Debug,
}

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Start the dashboard web UI
    #[arg(short, long)]
    dashboard: bool,

    /// Port to listen on
    #[arg(short, long, env = "PORT", default_value_t = 3000)]
    port: u16,

    /// Host to listen on
    #[arg(long, env = "HOST", default_value = "127.0.0.1")]
    host: String,

    /// Log level: info or debug
    #[arg(short, long, value_enum)]
    log_level: Option<LogLevel>,

    /// Disable logging of the full workflow JSON request to ComfyUI in debug mode
    #[arg(long)]
    no_log_workflow: bool,

    /// Search and remove files saved to disk by ComfyUI save nodes.
    /// Paths resolve from the working directory unless absolute.
    #[arg(long)]
    cleanup: Option<String>,

    /// Search and remove temporary uploaded files from ComfyUI input directory.
    /// Paths resolve from the working directory unless absolute.
    #[arg(long)]
    cleanup_input: Option<String>,

    /// Send image workflows to a separate ComfyUI server.
    #[arg(long, value_parser = parse_image_url)]
    image_comfyui_url: Option<String>,

    /// Local mount of the image server's input/comfy-serve directory.
    #[arg(long, requires = "image_comfyui_url", value_parser = parse_upload_dir)]
    image_cleanup_input: Option<std::path::PathBuf>,

    /// Expand binary payloads in debug logs instead of showing [binary/(type)]
    #[arg(long)]
    log_expand_binary: bool,

    /// Allowed CORS origin(s) for browser cross-origin requests (repeatable).
    /// If omitted, no CORS headers are sent and cross-origin browser requests will fail.
    #[arg(long, env = "CORS_ORIGIN", value_delimiter = ',')]
    cors_origin: Vec<String>,
}

#[cfg(feature = "dashboard")]
#[derive(RustEmbed)]
#[folder = "frontend/dist"]
struct FrontendAssets;

#[derive(Clone)]
struct AppState {
    config: Arc<RwLock<Config>>,
    image_client: Arc<comfy::ComfyClient>,
    comfy_client: Arc<comfy::ComfyClient>,
    dashboard_token: Arc<RwLock<Option<String>>>,
    password_hash: Arc<RwLock<String>>,
    api_keys: Arc<Vec<String>>,
    temp_images: Arc<RwLock<std::collections::HashMap<String, Vec<u8>>>>,
    log_expand_binary: bool,
}

fn parse_image_url(value: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(value).map_err(|e| e.to_string())?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host()
        || url.query().is_some() || url.fragment().is_some()
    {
        return Err("Expected an HTTP or HTTPS base URL".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn parse_upload_dir(value: &str) -> Result<std::path::PathBuf, String> {
    let dir = std::path::PathBuf::from(value);
    if !dir.is_dir() {
        return Err("Expected a mounted upload directory".into());
    }
    Ok(dir)
}

impl AppState {
    fn client_for(&self, workflow: &serde_json::Value) -> &Arc<comfy::ComfyClient> {
        if comfy::is_image_workflow(workflow) {
            &self.image_client
        } else {
            &self.comfy_client
        }
    }
}

async fn list_workflows_handler(State(state): State<AppState>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    let token = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("").replace("Bearer ", "");
    let expected = state.dashboard_token.read().await.clone().unwrap_or_default();
    if expected.is_empty() || token != expected { return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }

    match comfy::get_workflows() {
        Ok(workflows) => {
            (StatusCode::OK, Json(workflows)).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

async fn get_config_handler(State(state): State<AppState>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    let token = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("").replace("Bearer ", "");
    let expected = state.dashboard_token.read().await.clone().unwrap_or_default();
    if expected.is_empty() || token != expected { return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }

    let config = state.config.read().await;
    (StatusCode::OK, Json(config.clone())).into_response()
}

async fn update_config_handler(State(state): State<AppState>, headers: axum::http::HeaderMap, Json(new_config): Json<Config>) -> impl IntoResponse {
    let token = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("").replace("Bearer ", "");
    let expected = state.dashboard_token.read().await.clone().unwrap_or_default();
    if expected.is_empty() || token != expected { return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }

    let mut config = state.config.write().await;
    *config = new_config.clone();
    
    if let Err(e) = config::save_config(&config, "config.toml") {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to save config: {}", e)).into_response();
    }
    
    (StatusCode::OK, "Config updated").into_response()
}

#[derive(serde::Deserialize)]
struct LoginRequest {
    password: String,
}

async fn login_handler(State(state): State<AppState>, Json(payload): Json<LoginRequest>) -> impl IntoResponse {
    let mut hash = state.password_hash.write().await;
    
    if hash.is_empty() {
        // First run setup
        let new_hash = crate::auth::hash_password(&payload.password);
        // Save to .env (simple approach: append or rewrite)
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(".env").unwrap();
        writeln!(file, "DASHBOARD_PASSWORD_HASH='{}'", new_hash).unwrap();
        writeln!(file, "API_KEYS=''").unwrap();
        *hash = new_hash.clone();
        
        // Also generate a token for session
        let token = uuid::Uuid::new_v4().to_string();
        *state.dashboard_token.write().await = Some(token.clone());
        return (StatusCode::OK, Json(serde_json::json!({"token": token, "is_new": true}))).into_response();
    }

    if crate::auth::verify_password(&payload.password, &hash) {
        let token = uuid::Uuid::new_v4().to_string();
        *state.dashboard_token.write().await = Some(token.clone());
        (StatusCode::OK, Json(serde_json::json!({"token": token}))).into_response()
    } else {
        (StatusCode::UNAUTHORIZED, "Invalid password").into_response()
    }
}

async fn check_auth_handler(State(state): State<AppState>, req: axum::extract::Request) -> impl IntoResponse {
    let auth_header = req.headers().get("Authorization").and_then(|h| h.to_str().ok());
    if let Some(auth) = auth_header {
        let token = auth.replace("Bearer ", "");
        let expected = state.dashboard_token.read().await.clone().unwrap_or_default();
        if !expected.is_empty() && token == expected {
            return (StatusCode::OK, "Authenticated").into_response();
        }
    }
    (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
}

#[derive(serde::Deserialize, serde::Serialize)]
struct GenerateRequest {
    workflow: String,
    params: std::collections::HashMap<String, serde_json::Value>,
}

// ComfyUI's default upload limit plus room for Base64 and the JSON envelope.
const MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;
const MAX_GENERATE_BODY: usize = 140 * 1024 * 1024;

/// Downloads an `http(s)` URL or decodes a Base64 string (optionally a `data:` URI) into raw bytes.
async fn decode_input_bytes(input_str: &str) -> Result<Vec<u8>, String> {
    let input_str = input_str.trim();
    if input_str.is_empty() {
        return Err("Empty media value".to_string());
    }
    if input_str.starts_with("http://") || input_str.starts_with("https://") {
        let mut res = reqwest::get(input_str).await.and_then(reqwest::Response::error_for_status)
            .map_err(|e| format!("Media download failed: {}", e.without_url()))?;
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.without_url().to_string())? {
            if bytes.len() + chunk.len() > MAX_UPLOAD_BYTES {
                return Err("Media file exceeds 100 MiB".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    } else {
        use base64::Engine;
        let b64_str = match input_str.find("base64,") {
            Some(idx) => &input_str[idx + 7..],
            None => input_str,
        };
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64_str.trim()).map_err(|e| format!("Base64 Error: {}", e))?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err("Media file exceeds 100 MiB".into());
        }
        Ok(bytes)
    }
}

/// Cheap magic-byte check so non-image data is rejected with a clear 400 instead of failing inside ComfyUI.
fn looks_like_image(b: &[u8]) -> bool {
    b.starts_with(b"\x89PNG\r\n\x1a\n")
        || b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(b"GIF8")
        || b.starts_with(b"BM")
        || (b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP")
}

// Check the MP4 container before uploading. The ComfyUI loader validates the streams.
fn is_mp4(mut data: &[u8]) -> bool {
    if data.get(4..8) != Some(b"ftyp") || !matches!(data.get(8..12),
        Some(b"isom" | b"mp41" | b"mp42" | b"avc1" | b"iso2" | b"iso3" | b"iso4" | b"iso5" | b"iso6" | b"iso7" | b"iso8" | b"iso9")) {
        return false;
    }
    let (mut video, mut media) = (false, false);
    while data.len() >= 8 {
        let (size, header) = match u32::from_be_bytes(data[..4].try_into().unwrap()) {
            0 => (data.len(), 8),
            1 if data.len() >= 16 => (u64::from_be_bytes(data[8..16].try_into().unwrap()) as usize, 16),
            n => (n as usize, 8),
        };
        let Some(payload) = data.get(header..size) else { return false };
        match &data[4..8] {
            b"moov" => video = payload.windows(16).any(|w| &w[..4] == b"hdlr" && &w[12..] == b"vide"),
            b"mdat" => media |= !payload.is_empty(),
            _ => {}
        }
        data = &data[size..];
    }
    video && media && data.is_empty()
}

fn audio_extension(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WAVE") => Some("wav"),
        b if b.starts_with(b"fLaC") => Some("flac"),
        b if b.starts_with(b"OggS") => Some("ogg"),
        b if b.starts_with(b"ID3") || matches!(b, [0xff, 0xe0..=0xff, ..]) => Some("mp3"),
        _ => None,
    }
}

async fn process_image_input(
    input_str: &str,
    target: &crate::config::FieldInputTarget,
    comfy_client: &crate::comfy::ComfyClient,
    temp_images: &Arc<RwLock<std::collections::HashMap<String, Vec<u8>>>>,
    host_header: Option<&str>,
    video_workflow: bool,
) -> Result<(String, Option<String>), String> {
    if target == &crate::config::FieldInputTarget::Text {
        return Ok((input_str.to_string(), None));
    }

    let is_url = input_str.starts_with("http://") || input_str.starts_with("https://");
    
    if is_url && target == &crate::config::FieldInputTarget::ImageUrl {
        return Ok((input_str.to_string(), None));
    }

    let raw_bytes = decode_input_bytes(input_str).await?;

    if video_workflow {
        match target {
            config::FieldInputTarget::ComfyUpload if !looks_like_image(&raw_bytes) =>
                return Err("Expected PNG, JPEG, WebP, GIF or BMP".into()),
            config::FieldInputTarget::AudioUpload if audio_extension(&raw_bytes).is_none() =>
                return Err("Expected WAV, MP3, FLAC or Ogg".into()),
            _ => {}
        }
    }
    process_raw_image_bytes(raw_bytes, target, comfy_client, temp_images, host_header).await
}

async fn process_raw_image_bytes(
    raw_bytes: Vec<u8>,
    target: &crate::config::FieldInputTarget,
    comfy_client: &crate::comfy::ComfyClient,
    temp_images: &Arc<RwLock<std::collections::HashMap<String, Vec<u8>>>>,
    host_header: Option<&str>,
) -> Result<(String, Option<String>), String> {
    match target {
        crate::config::FieldInputTarget::ImageBase64 => {
            use base64::Engine;
            Ok((base64::engine::general_purpose::STANDARD.encode(&raw_bytes), None))
        }
        crate::config::FieldInputTarget::ImageUrl => {
            let id = uuid::Uuid::new_v4().to_string();
            temp_images.write().await.insert(id.clone(), raw_bytes);
            let host = host_header.unwrap_or("127.0.0.1:3000");
            Ok((format!("http://{}/api/temp-images/{}", host, id), Some(id)))
        }
        crate::config::FieldInputTarget::ComfyUpload => {
            let filename = format!("comfy_serve_temp_{}.png", uuid::Uuid::new_v4());
            let name = comfy_client.upload_file(raw_bytes, &filename).await?;
            Ok((name, None))
        }
        crate::config::FieldInputTarget::AudioUpload => {
            let ext = audio_extension(&raw_bytes).unwrap_or("wav");
            let filename = format!("comfy_serve_temp_{}.{}", uuid::Uuid::new_v4(), ext);
            let name = comfy_client.upload_file(raw_bytes, &filename).await?;
            Ok((name, None))
        }
        crate::config::FieldInputTarget::VideoUpload => {
            if !is_mp4(&raw_bytes) {
                return Err("Expected an MP4 file with a video track".into());
            }
            let filename = format!("comfy_serve_temp_{}.mp4", uuid::Uuid::new_v4());
            let name = comfy_client.upload_file(raw_bytes, &filename).await?;
            Ok((name, None))
        }
        _ => Err("Invalid target for raw image bytes".to_string()),
    }
}

/// Removes uploaded ComfyUI input files and temp-hosted images when dropped, so cleanup also runs
/// when the client disconnects and axum drops the handler future mid-flight.
struct CleanupGuard {
    comfy_client: Arc<comfy::ComfyClient>,
    temp_images: Arc<RwLock<std::collections::HashMap<String, Vec<u8>>>>,
    files: Vec<String>,
    ids: Vec<String>,
}

impl CleanupGuard {
    fn new(state: &AppState, client: &Arc<comfy::ComfyClient>) -> Self {
        Self {
            comfy_client: client.clone(),
            temp_images: state.temp_images.clone(),
            files: Vec::new(),
            ids: Vec::new(),
        }
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if self.files.is_empty() && self.ids.is_empty() {
            return;
        }
        let client = self.comfy_client.clone();
        let temp_images = self.temp_images.clone();
        let files = std::mem::take(&mut self.files);
        let ids = std::mem::take(&mut self.ids);
        tokio::spawn(async move {
            if !files.is_empty() {
                client.cleanup_files(&files).await;
            }
            if !ids.is_empty() {
                let mut temp = temp_images.write().await;
                for id in ids {
                    temp.remove(&id);
                }
            }
        });
    }
}

/// Adds a `LoadImage` node (`reference_N`) for every uploaded file and links it to
/// `<field_prefix><N>` of the configured node, so images become optional workflow inputs.
fn inject_reference_images(
    wf_json: &mut serde_json::Value,
    cfg: &crate::config::ImageInputsConfig,
    uploaded_names: &[String],
) -> Result<(), String> {
    let obj = wf_json.as_object_mut().ok_or("Workflow JSON is not an object")?;
    if !obj.contains_key(&cfg.node_id) {
        return Err(format!("Image input node '{}' not found in workflow", cfg.node_id));
    }
    for (i, name) in uploaded_names.iter().enumerate() {
        let n = i + 1;
        let mut node_id = format!("reference_{}", n);
        while obj.contains_key(&node_id) {
            node_id.push('_');
        }
        obj.insert(node_id.clone(), serde_json::json!({
            "class_type": "LoadImage",
            "inputs": { "image": name },
        }));
        if let Some(inputs) = obj.get_mut(&cfg.node_id).and_then(|nd| nd.get_mut("inputs")).and_then(|i| i.as_object_mut()) {
            inputs.insert(format!("{}{}", cfg.field_prefix, n), serde_json::json!([node_id, 0]));
        }
    }
    Ok(())
}

/// Uploads each image (URL or Base64) to ComfyUI and returns the stored filenames.
async fn upload_reference_images(
    sources: &[String],
    cfg: &crate::config::ImageInputsConfig,
    comfy_client: &crate::comfy::ComfyClient,
    temp_images: &Arc<RwLock<std::collections::HashMap<String, Vec<u8>>>>,
) -> Result<Vec<String>, String> {
    if let Some(max) = cfg.max_images {
        if sources.len() > max {
            return Err(format!("Too many images: {} (max {})", sources.len(), max));
        }
    }
    let mut names = Vec::new();
    for (i, src) in sources.iter().enumerate() {
        let result = async {
            let bytes = decode_input_bytes(src).await?;
            if !looks_like_image(&bytes) {
                return Err("data is not a supported image (PNG, JPEG, WebP, GIF or BMP)".to_string());
            }
            process_raw_image_bytes(bytes, &crate::config::FieldInputTarget::ComfyUpload, comfy_client, temp_images, None).await
        }.await;
        match result {
            Ok((name, _)) => names.push(name),
            Err(e) => {
                comfy_client.cleanup_files(&names).await;
                return Err(format!("image #{}: {}", i + 1, e));
            }
        }
    }
    Ok(names)
}

/// Validate before uploading anything. Remove unused optional media nodes and all their
/// output links, including audio, frame count and FPS from the same video loader.
fn prepare_video_inputs(
    workflow: &mut serde_json::Value,
    config: &config::WorkflowConfig,
    request: &mut GenerateRequest,
) -> Result<(), String> {
    let fields = &config.exposed_fields;
    for key in request.params.keys() {
        if !fields.iter().any(|field| field.exposed_as == *key)
            && !(key == "images" && config.image_inputs.is_some()) {
            return Err(format!("Unknown video parameter: {key}"));
        }
    }

    let output = comfy::video_output(workflow).ok_or("Missing video output")?.to_owned();
    let nodes = workflow.as_object_mut().ok_or("Invalid workflow")?;
    let mut pending = vec![output.as_str()];
    let mut connected = std::collections::HashSet::new();
    while let Some(id) = pending.pop() {
        if connected.insert(id) {
            let inputs = nodes.get(id).and_then(|node| node["inputs"].as_object())
                .ok_or_else(|| format!("Invalid node: {id}"))?;
            pending.extend(inputs.values().filter_map(|v| v.get(0)?.as_str()));
        }
    }

    let mut skipped = std::collections::HashSet::new();
    for field in fields {
        let name = &field.exposed_as;
        let id = field.original_node_id.as_str();
        if !connected.contains(id) || nodes[id]["inputs"].get(&field.original_field_name).is_none() {
            return Err(format!("Invalid or disconnected video binding: {name}"));
        }
        let Some(value) = request.params.get_mut(name) else {
            if field.required {
                return Err(format!("Missing required parameter: {name}"));
            }
            if field.input_target.is_upload() {
                skipped.insert(id);
            }
            continue;
        };
        if value.is_null() || value.is_object() || value.is_array()
            || (field.input_target.is_upload() && !value.is_string())
            || (nodes[id]["class_type"] == "PrimitiveStringMultiline" && !value.is_string())
            || ((field.input_target.is_upload() || field.required) && value.as_str().is_some_and(|s| s.trim().is_empty())) {
            return Err(format!("Invalid or empty parameter: {name}"));
        }
        if nodes[id]["class_type"] == "PrimitiveInt" && !field.is_value_map {
            let number = value.as_i64().or_else(|| value.as_str()?.parse().ok())
                .ok_or_else(|| format!("Expected an integer for {name}"))?;
            *value = number.into();
        }
    }

    for id in &skipped {
        nodes.remove(*id);
    }
    for node in nodes.values_mut() {
        let Some(inputs) = node["inputs"].as_object_mut() else { continue };
        let refs = |key: &String| key.starts_with("ref_images.") || key.starts_with("ref_videos.") || key.starts_with("ref_audios.");
        let had_refs = inputs.keys().any(refs);
        let had_frames = inputs.contains_key("first_frame") || inputs.contains_key("last_frame");
        inputs.retain(|_, v| !v.get(0).and_then(|v| v.as_str()).is_some_and(|id| skipped.contains(id)));
        if had_frames && !inputs.contains_key("first_frame") && !inputs.contains_key("last_frame") {
            return Err("Supply a first or last frame".into());
        }
        if had_refs && !inputs.keys().any(refs) {
            return Err("Supply at least one image, video or audio reference".into());
        }
        for key in inputs.keys().filter(|key| refs(key)) {
            if let Some((prefix, index)) = key.rsplit_once('_')
                && let Ok(i) = index.parse::<usize>()
                && i > 0 && !inputs.contains_key(&format!("{prefix}_{}", i - 1)) {
                return Err("Supply references of each type in order without gaps".into());
            }
        }
    }
    Ok(())
}

async fn generate_handler(State(state): State<AppState>, headers: axum::http::HeaderMap, Json(mut payload): Json<GenerateRequest>) -> impl IntoResponse {
    if !state.api_keys.is_empty() {
        let auth_header = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("");
        let token = auth_header.replace("Bearer ", "");
        if !state.api_keys.contains(&token) {
            return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response();
        }
    }

    tracing::debug!("API Generate Request: {}", payload.workflow);
    let config = state.config.read().await;
    
    // Check if workflow is active in config
    let wf_config = match config.workflows.get(&payload.workflow) {
        Some(c) if c.active => c.clone(),
        _ => return (StatusCode::BAD_REQUEST, "Workflow not active or not found").into_response(),
    };
    drop(config);

    // Load workflow JSON
    let mut workflows = match comfy::get_workflows() {
        Ok(w) => w,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load workflows").into_response(),
    };

    let mut wf_json = match workflows.remove(&payload.workflow) {
        Some(json) => json,
        None => return (StatusCode::BAD_REQUEST, "Workflow JSON not found").into_response(),
    };

    let video_workflow = comfy::video_output(&wf_json).is_some();
    if video_workflow && let Err(e) = prepare_video_inputs(&mut wf_json, &wf_config, &mut payload) {
        return (StatusCode::BAD_REQUEST, e).into_response();
    }
    let client = state.client_for(&wf_json);
    let mut cleanup = CleanupGuard::new(&state, client);
    let host_header = headers.get("host").and_then(|h| h.to_str().ok());

    // Required checks and apply mappings
    for field_map in &wf_config.exposed_fields {
        if field_map.required && !payload.params.contains_key(&field_map.exposed_as) {
            return (StatusCode::BAD_REQUEST, format!("Missing required parameter: {}", field_map.exposed_as)).into_response();
        }

        if let Some(val) = payload.params.get(&field_map.exposed_as) {
            let mut final_val;
            if field_map.input_target != crate::config::FieldInputTarget::Text {
                let Some(source) = val.as_str() else {
                    return (StatusCode::BAD_REQUEST, format!("Expected a URL or Base64 string for {}", field_map.exposed_as)).into_response();
                };
                match process_image_input(source, &field_map.input_target, client, &state.temp_images, host_header, video_workflow).await {
                    Ok((processed_str, temp_id)) => {
                        if field_map.input_target.is_upload() {
                            cleanup.files.push(processed_str.clone());
                        }
                        final_val = serde_json::Value::String(processed_str);
                        if let Some(id) = temp_id {
                            cleanup.ids.push(id);
                        }
                    }
                    Err(e) => return (StatusCode::BAD_REQUEST, format!("Media processing failed for {}: {}", field_map.exposed_as, e)).into_response(),
                }
            } else {
                final_val = val.clone();
            }
            if field_map.input_target == config::FieldInputTarget::Text && field_map.is_value_map {
                let incoming_str = val.as_str().map(str::to_owned).unwrap_or_else(|| val.to_string());
                let keys: Vec<&str> = field_map.map_keys.split(',').map(|s| s.trim()).collect();
                let values: Vec<&str> = field_map.map_values.split(',').map(|s| s.trim()).collect();
                
                if let Some(idx) = keys.iter().position(|&k| k == incoming_str) {
                    if let Some(mapped_val_str) = values.get(idx) {
                        final_val = serde_json::from_str(mapped_val_str)
                            .unwrap_or_else(|_| serde_json::Value::String(mapped_val_str.to_string()));
                    }
                }
            }

            // Apply to json
            if let Some(inputs) = wf_json.get_mut(&field_map.original_node_id)
                .and_then(|node| node.get_mut("inputs")).and_then(|v| v.as_object_mut()) {
                inputs.insert(field_map.original_field_name.clone(), final_val);
            }
        }
    }

    // Optional input images
    if let Some(images) = payload.params.get("images").filter(|v| !v.is_null()) {
        let Some(img_cfg) = &wf_config.image_inputs else {
            return (StatusCode::BAD_REQUEST, "This workflow does not support input images").into_response();
        };
        let sources: Vec<String> = match images {
            serde_json::Value::Array(a) => {
                let strs: Vec<String> = a.iter().filter_map(|v| v.as_str().map(String::from)).collect();
                if strs.len() != a.len() {
                    return (StatusCode::BAD_REQUEST, "`images` must be an array of URLs/Base64 strings").into_response();
                }
                strs
            }
            serde_json::Value::String(s) => vec![s.clone()],
            _ => return (StatusCode::BAD_REQUEST, "`images` must be an array of URLs/Base64 strings").into_response(),
        };
        match upload_reference_images(&sources, img_cfg, client, &state.temp_images).await {
            Ok(names) => {
                if let Err(e) = inject_reference_images(&mut wf_json, img_cfg, &names) {
                    client.cleanup_files(&names).await;
                    return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
                }
                cleanup.files.extend(names);
            }
            Err(e) => {
                return (StatusCode::BAD_REQUEST, format!("Image processing failed for images: {}", e)).into_response();
            }
        }
    }

    // Submit to ComfyUI
    let res = match client.submit_prompt(wf_json).await {
        Ok(output_assets) => {
            let first = output_assets.into_iter().next().unwrap();
            Response::builder()
                .header(header::CONTENT_TYPE, first.content_type.as_str())
                .header(header::CONTENT_DISPOSITION, format!("inline; filename=\"result.{}\"", first.extension))
                .body(Body::from(first.data))
                .unwrap()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };

    // Uploaded files and temp images are removed by `cleanup` on drop
    res
}

#[derive(serde::Deserialize, serde::Serialize)]
struct OpenAiImageRequest {
    prompt: String,
    model: Option<String>,
    size: Option<String>,
    n: Option<i64>,
}

impl OpenAiImageRequest {
    fn image_count(&self) -> Result<usize, &'static str> {
        match self.n.unwrap_or(1) {
            n @ 1..=10 => Ok(n as usize),
            _ => Err("n must be an integer from 1 to 10"),
        }
    }

    fn dimensions(&self) -> Result<Option<(u32, u32)>, &'static str> {
        let size = match self.size.as_deref() {
            None | Some("auto") => return Ok(None),
            Some(size) => size,
        };
        let invalid = "size must be auto or WIDTHxHEIGHT (16 to 16384 per side, multiples of 16, up to 4194304 pixels)";
        let (width, height) = size.split_once(['x', 'X']).ok_or(invalid)?;
        let dimension = |s: &str| {
            let value = s.parse::<u32>().map_err(|_| invalid)?;
            if s.starts_with('+') || !(16..=16384).contains(&value) || value % 16 != 0 {
                return Err(invalid);
            }
            Ok(value)
        };
        let (width, height) = (dimension(width)?, dimension(height)?);
        if width * height > 2048 * 2048 {
            return Err(invalid);
        }
        Ok(Some((width, height)))
    }
}

fn apply_generation_fields(
    workflow: &mut serde_json::Value,
    fields: &[config::WorkflowFieldMap],
    prompt: &str,
    size: Option<(u32, u32)>,
) -> Result<(), &'static str> {
    let (mut width_set, mut height_set) = (false, false);
    for field in fields {
        let value = match (field.exposed_as.as_str(), size) {
            ("prompt", _) => serde_json::Value::from(prompt),
            ("width", Some((width, _))) => {
                width_set = true;
                width.into()
            }
            ("height", Some((_, height))) => {
                height_set = true;
                height.into()
            }
            _ if field.randomize => rand::random::<u64>().into(),
            _ => continue,
        };
        if field.input_target != config::FieldInputTarget::Text {
            return Err("Generation fields must use the text input target");
        }
        let inputs = workflow
            .get_mut(&field.original_node_id)
            .and_then(|node| node.get_mut("inputs"))
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("Invalid workflow node for generation field")?;
        if size.is_some() && matches!(field.exposed_as.as_str(), "width" | "height")
            && !inputs.contains_key(&field.original_field_name)
        {
            return Err("Invalid workflow input for size");
        }
        inputs.insert(field.original_field_name.clone(), value);
    }
    if size.is_some() && !(width_set && height_set) {
        return Err("This workflow must expose both width and height to use size");
    }
    Ok(())
}

fn invalid_image_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({
        "error": { "message": message, "type": "invalid_request_error" }
    }))).into_response()
}

#[derive(serde::Serialize)]
struct OpenAiImageResponse {
    created: u64,
    data: Vec<OpenAiImageData>,
}

#[derive(serde::Serialize)]
struct OpenAiImageData {
    b64_json: Option<String>,
    url: Option<String>,
}

fn image_workflows() -> Result<std::collections::HashMap<String, serde_json::Value>, Response> {
    let mut workflows = comfy::get_workflows().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load workflows").into_response()
    })?;
    workflows.retain(|_, workflow| comfy::video_output(workflow).is_none());
    Ok(workflows)
}

async fn openai_generate_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    payload: Result<Json<OpenAiImageRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if !state.api_keys.is_empty() {
        let auth_header = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("");
        let token = auth_header.replace("Bearer ", "");
        if !state.api_keys.contains(&token) {
            return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response();
        }
    }

    let Json(payload) = match payload {
        Ok(request) => request,
        Err(e) if e.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            return invalid_image_request(&e.body_text());
        }
        Err(e) => return e.into_response(),
    };
    tracing::debug!("API OpenAI Request: {}", serde_json::to_string_pretty(&payload).unwrap_or_default());
    let config = state.config.read().await;
    
    if !config.enable_openai_compat {
        return (StatusCode::FORBIDDEN, "OpenAI compat is disabled").into_response();
    }

    let count = match payload.image_count() {
        Ok(n) => n,
        Err(e) => return invalid_image_request(e),
    };
    let size = match payload.dimensions() {
        Ok(size) => size,
        Err(e) => return invalid_image_request(e),
    };

    // Use requested model or fallback to first active workflow
    let mut workflows = match image_workflows() {
        Ok(w) => w,
        Err(e) => return e,
    };
    let mut target_workflow = if let Some(m) = payload.model {
        m
    } else {
        match config.workflows.iter().find(|(name, c)| c.active && workflows.contains_key(*name)) {
            Some((k, _)) => k.clone(),
            None => return (StatusCode::BAD_REQUEST, "No active workflows configured").into_response(),
        }
    };

    let wf_config = match config.workflows.get(&target_workflow) {
        Some(c) if c.active => c,
        _ => {
            // Attempt to recover if the client slugified the model name (e.g. replacing _ with -)
            let alt_target = target_workflow.replace("-", "_");
            if let Some(c) = config.workflows.get(&alt_target) {
                if c.active {
                    target_workflow = alt_target;
                    c
                } else {
                    return (StatusCode::BAD_REQUEST, "Workflow not active or not found").into_response();
                }
            } else {
                return (StatusCode::BAD_REQUEST, "Workflow not active or not found").into_response();
            }
        }
    };

    let template = match workflows.remove(&target_workflow) {
        Some(json) => json,
        None => return invalid_image_request("Image workflow not found"),
    };

    let client = state.client_for(&template);
    let fields = wf_config.exposed_fields.clone();
    drop(config);
    drop(workflows);

    // Keep the workflow's GPU batch size and sample new random fields for each run.
    use base64::Engine;
    let mut data = Vec::with_capacity(count);
    for _ in 0..count {
        let mut workflow = template.clone();
        if let Err(e) = apply_generation_fields(&mut workflow, &fields, &payload.prompt, size) {
            return invalid_image_request(e);
        }
        let assets = match client.submit_prompt(workflow).await {
            Ok(assets) => assets,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        };
        data.push(OpenAiImageData {
            b64_json: Some(base64::engine::general_purpose::STANDARD.encode(&assets[0].data)),
            url: None,
        });
    }

    Json(OpenAiImageResponse {
        created: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        data,
    }).into_response()
}

async fn openai_edits_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    bytes: axum::body::Bytes,
) -> impl IntoResponse {
    if !state.api_keys.is_empty() {
        let auth_header = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("");
        let token = auth_header.replace("Bearer ", "");
        if !state.api_keys.contains(&token) {
            return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response();
        }
    }

    let config = state.config.read().await;
    if !config.enable_openai_compat {
        return (StatusCode::FORBIDDEN, "OpenAI compat is disabled").into_response();
    }

    let content_type = headers.get(axum::http::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
        
    let boundary = if let Some(idx) = content_type.find("boundary=") {
        content_type[idx + 9..].trim().to_string()
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": {"message": "Missing boundary in content-type", "type": "invalid_request_error"}}))
        ).into_response();
    };

    let mut prompt: Option<String> = None;
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut all_images: Vec<Vec<u8>> = Vec::new();
    let mut model: Option<String> = None;
    
    let parts = parse_lenient_multipart(&bytes, &boundary);
    for (name, _filename, data) in parts {
        if name == "prompt" {
            prompt = String::from_utf8(data).ok();
        } else if name == "image" || name == "image[]" {
            all_images.push(data.clone());
            image_bytes = Some(data);
        } else if name == "model" {
            model = String::from_utf8(data).ok();
        }
    }
    
    let prompt = match prompt {
        Some(p) => p,
        None => return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": {"message": "Missing prompt field", "type": "invalid_request_error"}}))
        ).into_response(),
    };
    
    let image_bytes = match image_bytes {
        Some(b) => b,
        None => return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": {"message": "Missing image field", "type": "invalid_request_error"}}))
        ).into_response(),
    };

    let mut workflows = match image_workflows() {
        Ok(w) => w,
        Err(e) => return e,
    };
    let mut target_workflow = if let Some(m) = model {
        m
    } else {
        match config.workflows.iter().find(|(name, c)| c.active && workflows.contains_key(*name)) {
            Some((k, _)) => k.clone(),
            None => return (StatusCode::BAD_REQUEST, "No active workflows configured").into_response(),
        }
    };

    let wf_config = match config.workflows.get(&target_workflow) {
        Some(c) if c.active => c,
        _ => {
            let alt_target = target_workflow.replace("-", "_");
            if let Some(c) = config.workflows.get(&alt_target) {
                if c.active {
                    target_workflow = alt_target;
                    c
                } else {
                    return (StatusCode::BAD_REQUEST, "Workflow is inactive").into_response();
                }
            } else {
                return (StatusCode::BAD_REQUEST, format!("Workflow '{}' not found", target_workflow)).into_response();
            }
        }
    };

    let mut wf_json = match workflows.remove(&target_workflow) {
        Some(json) => json,
        None => return invalid_image_request("Image workflow not found"),
    };
    
    let host_header = headers.get("host").and_then(|h| h.to_str().ok());
    let client = state.client_for(&wf_json);
    let mut cleanup = CleanupGuard::new(&state, client);

    if let Some(img_cfg) = &wf_config.image_inputs {
        let mut names = Vec::new();
        if let Some(max) = img_cfg.max_images {
            if all_images.len() > max {
                return (StatusCode::BAD_REQUEST, format!("Too many images: {} (max {})", all_images.len(), max)).into_response();
            }
        }
        for (i, bytes) in all_images.iter().enumerate() {
            if !looks_like_image(bytes) {
                return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": {"message": format!("image #{} is not a supported image (PNG, JPEG, WebP, GIF or BMP)", i + 1), "type": "invalid_request_error"}}))).into_response();
            }
            match process_raw_image_bytes(bytes.clone(), &crate::config::FieldInputTarget::ComfyUpload, client, &state.temp_images, host_header).await {
                Ok((name, _)) => names.push(name),
                Err(e) => {
                    client.cleanup_files(&names).await;
                    return (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to process image: {}", e)).into_response();
                }
            }
        }
        if let Err(e) = inject_reference_images(&mut wf_json, img_cfg, &names) {
            client.cleanup_files(&names).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
        }
        cleanup.files.extend(names);
    }

    for field_map in &wf_config.exposed_fields {
        let mut final_val = None;

        if field_map.exposed_as == "prompt" {
            final_val = Some(serde_json::Value::String(prompt.clone()));
        } else if field_map.exposed_as == "image" && wf_config.image_inputs.is_none() {
            match process_raw_image_bytes(image_bytes.clone(), &field_map.input_target, client, &state.temp_images, host_header).await {
                Ok((res_val, cleanup_id)) => {
                    if field_map.input_target.is_upload() {
                        cleanup.files.push(res_val.clone());
                    }
                    final_val = Some(serde_json::Value::String(res_val));
                    if let Some(id) = cleanup_id {
                        cleanup.ids.push(id);
                    }
                }
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to process image: {}", e)).into_response(),
            }
        } else if field_map.randomize {
            let random_seed: u64 = rand::random();
            final_val = Some(serde_json::Value::Number(random_seed.into()));
        }

        if let Some(val) = final_val {
            if let Some(node) = wf_json.get_mut(&field_map.original_node_id) {
                if let Some(inputs) = node.get_mut("inputs") {
                    inputs.as_object_mut().unwrap().insert(field_map.original_field_name.clone(), val);
                }
            }
        }
    }

    let submit_result = client.submit_prompt(wf_json).await;

    // Uploaded files and temp images are removed by `cleanup` on drop
    match submit_result {
        Ok(output_assets) => {
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&output_assets[0].data);
            
            let res = OpenAiImageResponse {
                created: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
                data: vec![OpenAiImageData {
                    b64_json: Some(b64),
                    url: None, 
                }],
            };

            (StatusCode::OK, Json(res)).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

#[derive(serde::Serialize)]
struct OpenAiModelListResponse {
    object: String,
    data: Vec<OpenAiModel>,
}

#[derive(serde::Serialize)]
struct OpenAiModel {
    id: String,
    object: String,
    created: u64,
    owned_by: String,
}

async fn openai_models_handler(State(state): State<AppState>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    if !state.api_keys.is_empty() {
        let auth_header = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("");
        let token = auth_header.replace("Bearer ", "");
        if !state.api_keys.contains(&token) {
            return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response();
        }
    }

    let config = state.config.read().await;
    
    if !config.enable_openai_compat {
        return (StatusCode::FORBIDDEN, "OpenAI compat is disabled").into_response();
    }

    let workflows = match image_workflows() {
        Ok(w) => w,
        Err(e) => return e,
    };

    let mut models = Vec::new();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

    for (name, c) in &config.workflows {
        if c.active && workflows.contains_key(name) {
            models.push(OpenAiModel {
                id: name.clone(),
                object: "model".to_string(),
                created: now,
                owned_by: "comfy-serve".to_string(),
            });
        }
    }

    let res = OpenAiModelListResponse {
        object: "list".to_string(),
        data: models,
    };

    (StatusCode::OK, Json(res)).into_response()
}

async fn openapi_spec_handler(State(state): State<AppState>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    if !state.api_keys.is_empty() {
        let auth_header = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("");
        let token = auth_header.replace("Bearer ", "");
        if !state.api_keys.contains(&token) {
            return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response();
        }
    }

    let config = state.config.read().await;
    
    if !config.enable_openai_compat {
        return (StatusCode::FORBIDDEN, "OpenAI compat is disabled").into_response();
    }

    let spec = serde_json::json!({
        "openapi": "3.0.0",
        "info": {
            "title": "comfy-serve OpenAI Compatible API",
            "version": "1.0.0",
            "description": "OpenAI compatible endpoints mapping to ComfyUI Workflows"
        },
        "servers": [
            {
                "url": "/v1"
            }
        ],
        "paths": {
            "/models": {
                "get": {
                    "summary": "List available models (workflows)",
                    "responses": {
                        "200": {
                            "description": "Successful response"
                        }
                    }
                }
            },
            "/images/generations": {
                "post": {
                    "summary": "Create images from a prompt",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "prompt": { "type": "string" },
                                        "model": { "type": "string" },
                                        "size": {
                                            "type": "string",
                                            "default": "auto",
                                            "example": "1024x768",
                                            "description": "Use auto for workflow dimensions or WIDTHxHEIGHT with exposed width and height. Both sides must be multiples of 16 from 16 to 16384, up to 4194304 pixels in total."
                                        },
                                        "n": { "type": "integer", "minimum": 1, "maximum": 10, "default": 1 }
                                    },
                                    "required": ["prompt"]
                                }
                            }
                        }
                    },
                    "responses": {
                        "200": { "description": "One data entry with b64_json per generated image" },
                        "400": { "description": "Invalid request or unsupported workflow dimensions" }
                    }
                }
            },
            "/images/edits": {
                "post": {
                    "summary": "Edit or create image from multipart form data",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "multipart/form-data": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "prompt": { "type": "string" },
                                        "image": { "type": "string", "format": "binary" },
                                        "model": { "type": "string" }
                                    },
                                    "required": ["prompt", "image"]
                                }
                            }
                        }
                    },
                    "responses": {
                        "200": { "description": "Successful image edit" }
                    }
                }
            }
        }
    });

    (StatusCode::OK, Json(spec)).into_response()
}

#[derive(serde::Serialize)]
struct NativeModelInfo {
    id: String,
    fields: Vec<crate::config::WorkflowFieldMap>,
    supports_images: bool,
}

async fn native_models_handler(State(state): State<AppState>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    if !state.api_keys.is_empty() {
        let auth_header = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("");
        let token = auth_header.replace("Bearer ", "");
        if !state.api_keys.contains(&token) {
            return (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response();
        }
    }

    let config = state.config.read().await;
    
    let workflows = match comfy::get_workflows() {
        Ok(w) => w,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load workflows").into_response(),
    };

    let mut models = Vec::new();

    for (name, c) in &config.workflows {
        if c.active && workflows.contains_key(name) {
            models.push(NativeModelInfo {
                id: name.clone(),
                fields: c.exposed_fields.clone(),
                supports_images: c.image_inputs.is_some(),
            });
        }
    }

    (StatusCode::OK, Json(models)).into_response()
}

#[derive(serde::Deserialize)]
struct RestructureRequest {
    workflow: String,
    prompt: String,
    model: Option<String>,
}

async fn restructure_handler(State(state): State<AppState>, headers: axum::http::HeaderMap, Json(payload): Json<RestructureRequest>) -> impl IntoResponse {
    let token = headers.get("Authorization").and_then(|h| h.to_str().ok()).unwrap_or("").replace("Bearer ", "");
    let expected = state.dashboard_token.read().await.clone().unwrap_or_default();
    if expected.is_empty() || token != expected { return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }

    let config = state.config.read().await.clone();
    
    let mut llm_config = match config.llm {
        Some(l) => l,
        None => return (StatusCode::BAD_REQUEST, "LLM not configured").into_response(),
    };
    
    if let Some(m) = payload.model {
        if !m.trim().is_empty() {
            llm_config.model = Some(m);
        } else {
            llm_config.model = None;
        }
    }

    let mut workflows = match comfy::get_workflows() {
        Ok(w) => w,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load workflows").into_response(),
    };

    let wf_json = match workflows.remove(&payload.workflow) {
        Some(json) => json,
        None => return (StatusCode::BAD_REQUEST, "Workflow JSON not found").into_response(),
    };

    match crate::llm::restructure_workflow(&llm_config, &wf_json, &payload.prompt).await {
        Ok(mappings) => (StatusCode::OK, Json(mappings)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

async fn get_temp_image_handler(State(state): State<AppState>, axum::extract::Path(id): axum::extract::Path<String>) -> impl IntoResponse {
    let images = state.temp_images.read().await;
    if let Some(bytes) = images.get(&id) {
        Response::builder()
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(bytes.clone()))
            .unwrap()
    } else {
        (StatusCode::NOT_FOUND, "Image not found or expired").into_response()
    }
}

#[cfg(feature = "dashboard")]
async fn static_handler(uri: Uri) -> impl IntoResponse {
    let mut path = uri.path().trim_start_matches('/').to_string();

    if path.is_empty() {
        path = "index.html".to_string();
    }

    match FrontendAssets::get(path.as_str()) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            Response::builder()
                .header(header::CONTENT_TYPE, mime.as_ref())
                .body(Body::from(content.data))
                .unwrap()
        }
        None => {
            // Fallback to index.html for SPA routing
            match FrontendAssets::get("index.html") {
                Some(content) => {
                    let mime = mime_guess::from_path("index.html").first_or_octet_stream();
                    Response::builder()
                        .header(header::CONTENT_TYPE, mime.as_ref())
                        .body(Body::from(content.data))
                        .unwrap()
                }
                None => {
                    Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Body::from("404 Not Found. Did you build the frontend?"))
                        .unwrap()
                }
            }
        }
    }
}

fn parse_lenient_multipart(body: &[u8], boundary: &str) -> Vec<(String, Option<String>, Vec<u8>)> {
    let mut parts = Vec::new();
    let boundary_bytes = format!("--{}", boundary).into_bytes();
    
    let mut positions = Vec::new();
    let mut i = 0;
    while i < body.len() {
        if body[i..].starts_with(&boundary_bytes) {
            positions.push(i);
            i += boundary_bytes.len();
        } else {
            i += 1;
        }
    }

    for window in positions.windows(2) {
        let start = window[0] + boundary_bytes.len();
        let end = window[1];
        
        let mut part_data = &body[start..end];
        
        while part_data.starts_with(b"\r") || part_data.starts_with(b"\n") {
            part_data = &part_data[1..];
        }
        while part_data.ends_with(b"\r") || part_data.ends_with(b"\n") {
            part_data = &part_data[..part_data.len()-1];
        }

        let headers_end;
        let data_start;
        
        if let Some(pos) = part_data.windows(4).position(|w| w == b"\r\n\r\n") {
            headers_end = pos;
            data_start = pos + 4;
        } else if let Some(pos) = part_data.windows(2).position(|w| w == b"\n\n") {
            headers_end = pos;
            data_start = pos + 2;
        } else {
            continue;
        }

        let headers_str = String::from_utf8_lossy(&part_data[..headers_end]);
        let data = &part_data[data_start..];

        let mut name = String::new();
        let mut filename = None;

        for line in headers_str.lines() {
            let line = line.trim();
            if line.to_lowercase().starts_with("content-disposition:") {
                if let Some(name_idx) = line.find("name=\"") {
                    let rest = &line[name_idx + 6..];
                    if let Some(end_idx) = rest.find("\"") {
                        name = rest[..end_idx].to_string();
                    }
                }
                if let Some(fname_idx) = line.find("filename=\"") {
                    let rest = &line[fname_idx + 10..];
                    if let Some(end_idx) = rest.find("\"") {
                        filename = Some(rest[..end_idx].to_string());
                    }
                }
            }
        }

        if !name.is_empty() {
            parts.push((name, filename, data.to_vec()));
        }
    }
    
    parts
}

async fn request_logger(
    State(app_state): State<AppState>,
    state: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl IntoResponse {
    let method = state.method().clone();
    let uri = state.uri().clone();
    
    // Get peer address from ConnectInfo
    let peer_addr = state
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let content_type = state.headers().get(axum::http::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_string();

    let is_debug = tracing::enabled!(tracing::Level::DEBUG);
    let is_multipart = content_type.starts_with("multipart/");

    let (state, body_str) = if uri.path() != "/api/generate" && (is_multipart || is_debug) {
        let (mut parts, body) = state.into_parts();
        let bytes = match axum::body::to_bytes(body, usize::MAX).await {
            Ok(b) => b,
            Err(_) => axum::body::Bytes::new(),
        };

        if is_multipart {
            if is_debug {
                tracing::debug!("First 20 bytes of body: {:?}", &bytes[..std::cmp::min(20, bytes.len())]);
            }
            let mut detected_boundary = None;
            // Find the first occurrence of "--" in the first 100 bytes
            if let Some(start_idx) = bytes.windows(2).take(100).position(|w| w == b"--") {
                let boundary_start = start_idx + 2;
                if let Some(end_offset) = bytes[boundary_start..].iter().position(|&b| b == b'\r' || b == b'\n') {
                    let boundary_end = boundary_start + end_offset;
                    if boundary_end > boundary_start {
                        if let Ok(b_str) = std::str::from_utf8(&bytes[boundary_start..boundary_end]) {
                            let b_trimmed = b_str.trim();
                            if !b_trimmed.is_empty() && b_trimmed.len() < 100 {
                                detected_boundary = Some(b_trimmed.to_string());
                            }
                        }
                    }
                }
            }

            if let Some(boundary) = detected_boundary {
                let new_content_type = format!("multipart/form-data; boundary={}", boundary);
                if let Ok(hv) = axum::http::HeaderValue::from_str(&new_content_type) {
                    parts.headers.insert(axum::http::header::CONTENT_TYPE, hv);
                }
            }
        }

        let body_str = if is_debug {
            if is_multipart && !app_state.log_expand_binary {
                let current_ct = parts.headers.get(axum::http::header::CONTENT_TYPE)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or(&content_type);
                
                let boundary = if let Some(idx) = current_ct.find("boundary=") {
                    current_ct[idx + 9..].trim().to_string()
                } else {
                    "".to_string()
                };

                let mut summary = String::new();
                summary.push_str(&format!("Multipart Payload (Content-Type: {}, Size: {} bytes):\n", current_ct, bytes.len()));
                
                let parsed_parts = parse_lenient_multipart(&bytes, &boundary);
                if parsed_parts.is_empty() {
                    summary.push_str("  [Warning: No fields found or failed to parse. Lenient parser returned 0 parts.]\n");
                    let len = bytes.len();
                    let start = String::from_utf8_lossy(&bytes[..std::cmp::min(500, len)]);
                    let end = if len > 500 {
                        String::from_utf8_lossy(&bytes[len - 500..])
                    } else {
                        std::borrow::Cow::Borrowed("")
                    };
                    summary.push_str(&format!("  [Raw Body Start]:\n{}\n", start));
                    summary.push_str(&format!("  [Raw Body End]:\n{}\n", end));
                } else {
                    for (name, filename, data) in parsed_parts {
                        let has_file = filename.is_some();
                        let mut is_text = false;
                        let mut text_val = String::new();
                        
                        if !has_file {
                            if let Ok(text) = String::from_utf8(data.clone()) {
                                is_text = true;
                                text_val = text;
                            }
                        }
                        
                        if is_text {
                            summary.push_str(&format!("  - {}: {}\n", name, text_val));
                        } else {
                            summary.push_str(&format!("  - {}: [binary data]\n", name));
                        }
                    }
                }
                Some(summary)
            } else {
                let is_binary = content_type.starts_with("image/") || content_type.starts_with("application/octet-stream");

                if is_binary && !app_state.log_expand_binary {
                    Some(format!("[binary/{}]", if content_type.is_empty() { "unknown" } else { &content_type }))
                } else {
                    let body_str = String::from_utf8_lossy(&bytes).to_string();
                    Some(body_str)
                }
            }
        } else {
            None
        };

        let state = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
        (state, body_str)
    } else {
        (state, None)
    };

    let response = next.run(state).await;
    let status = response.status();

    tracing::info!(
        "{} - \"{} {} HTTP/1.1 {}\"",
        peer_addr,
        method,
        uri,
        status
    );

    if let Some(body_str) = body_str {
        if status != axum::http::StatusCode::NOT_FOUND {
            tracing::debug!("Request payload: {}", body_str);
        }
    }

    response
}

async fn health_check() -> &'static str {
    "OK"
}

async fn shutdown_signal() {
    tokio::signal::ctrl_c()
        .await
        .expect("failed to install Ctrl+C handler");
    info!("Ctrl-C received, shutting down gracefully...");
}

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv(); // Load .env first so clap can pick up PORT
    let args = Args::parse();

    let level = match args.log_level {
        Some(LogLevel::Info) => tracing_subscriber::filter::LevelFilter::INFO,
        Some(LogLevel::Debug) => tracing_subscriber::filter::LevelFilter::DEBUG,
        None => tracing_subscriber::filter::LevelFilter::INFO,
    };
    tracing_subscriber::fmt().with_max_level(level).init();

    let config = config::load_config("config.toml");
    if let Ok(content) = std::fs::read_to_string("config.toml") {
        if content.contains("workflows") && !content.contains("input_target") {
            println!("Old config format detected (missing input_target mapping settings).");
            println!("Would you like to backup your old config and migrate it to the new format? (y/N)");
            let mut input = String::new();
            if std::io::stdin().read_line(&mut input).is_ok() && input.trim().eq_ignore_ascii_case("y") {
                let backup_path = "config.toml.bak";
                if let Ok(_) = std::fs::copy("config.toml", backup_path) {
                    if let Ok(_) = config::save_config(&config, "config.toml") {
                        println!("Migrated config and saved backup to {}", backup_path);
                    }
                }
            }
        }
    }

    let comfy_client_url = config.comfyui_url.clone();
    let log_workflow = !args.no_log_workflow;
    
    let cleanup_dir = if let Some(cleanup) = &args.cleanup {
        let path = std::path::Path::new(cleanup);
        let abs_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap().join(path)
        };
        
        if abs_path.is_dir() {
            tracing::info!("Disk cleanup enabled — searching '{}' for files saved by ComfyUI save nodes", abs_path.display());
            Some(abs_path)
        } else {
            tracing::warn!("Cleanup path '{}' is not a directory — cleanup disabled", abs_path.display());
            None
        }
    } else {
        None
    };

    let cleanup_input_dir = if let Some(cleanup_in) = &args.cleanup_input {
        let path = std::path::Path::new(cleanup_in);
        let abs_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap().join(path)
        };

        if abs_path.is_dir() {
            tracing::info!("Input cleanup enabled — searching '{}' for temporary upload files", abs_path.display());
            Some(abs_path)
        } else {
            tracing::warn!("Input cleanup path '{}' is not a directory — cleanup disabled", abs_path.display());
            None
        }
    } else {
        None
    };

    let comfy_client = Arc::new(comfy::ComfyClient::new(comfy_client_url, log_workflow, cleanup_dir, cleanup_input_dir));
    let image_client = match args.image_comfyui_url {
        Some(url) => Arc::new(comfy::ComfyClient::for_images(url, log_workflow, args.image_cleanup_input)),
        None => comfy_client.clone(),
    };
    
    let hash = std::env::var("DASHBOARD_PASSWORD_HASH").unwrap_or_default().trim().to_string();
    
    let api_keys_env = std::env::var("API_KEYS").unwrap_or_default();
    let api_keys: Vec<String> = api_keys_env
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    
    let state = AppState {
        config: Arc::new(RwLock::new(config)),
        comfy_client,
        image_client,
        dashboard_token: Arc::new(RwLock::new(None)),
        password_hash: Arc::new(RwLock::new(hash)),
        api_keys: Arc::new(api_keys),
        temp_images: Arc::new(RwLock::new(std::collections::HashMap::new())),
        log_expand_binary: args.log_expand_binary,
    };

    info!("Starting comfy-serve API server...");

    let mut app = Router::new()
        .route("/api/health", get(health_check))
        .route("/api/workflows", get(list_workflows_handler))
        .route("/api/models", get(native_models_handler))
        .route("/api/config", get(get_config_handler).post(update_config_handler))
        .route("/api/generate", post(generate_handler).layer(axum::extract::DefaultBodyLimit::max(MAX_GENERATE_BODY)))
        .route("/v1/images/generations", post(openai_generate_handler))
        .route("/v1/images/edits", post(openai_edits_handler))
        .route("/v1/models", get(openai_models_handler))
        .route("/v1/openapi.json", get(openapi_spec_handler))
        .route("/api/login", post(login_handler))
        .route("/api/auth_check", get(check_auth_handler))
        .route("/api/restructure", post(restructure_handler))
        .route("/api/temp-images/{id}", get(get_temp_image_handler))
        .with_state(state.clone());

        // Add more API routes here

    if args.dashboard {
        #[cfg(feature = "dashboard")]
        {
            info!("Dashboard enabled. Serving on /");
            // Serve static assets via fallback so it doesn't conflict with API
            app = app.fallback(static_handler);
        }
        #[cfg(not(feature = "dashboard"))]
        {
            tracing::warn!("Dashboard was requested via --dashboard, but the binary was not compiled with the 'dashboard' feature.");
            app = app.fallback(|| async { (StatusCode::NOT_FOUND, "Dashboard feature disabled at compile time") });
        }
    } else {
        app = app.fallback(|| async { (StatusCode::NOT_FOUND, "Not Found") });
    }

    // Apply logger middleware last so it catches fallback (404) requests
    app = app
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(axum::middleware::from_fn_with_state(state.clone(), request_logger));

    if args.cors_origin.is_empty() {
        tracing::warn!(
            "No --cors-origin configured; cross-origin browser requests (fetch/XHR) to this API will fail CORS. \
             Set --cors-origin (or CORS_ORIGIN env var, comma-separated) to the origin(s) that should be allowed."
        );
    } else {
        let origins: Vec<axum::http::HeaderValue> = args
            .cors_origin
            .iter()
            .filter_map(|o| match o.parse::<axum::http::HeaderValue>() {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::warn!("Ignoring invalid --cors-origin value '{}': {}", o, e);
                    None
                }
            })
            .collect();

        let cors = CorsLayer::new()
            .allow_origin(origins)
            .allow_methods(Any)
            .allow_headers(Any);

        // Outermost layer so OPTIONS preflights are answered before hitting
        // route method-matching (which would otherwise 405) or other middleware.
        app = app.layer(cors);
    }

    let host_addr: std::net::IpAddr = args.host.parse().expect("Invalid IP address for --host");
    let addr = SocketAddr::from((host_addr, args.port));
    info!("Listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap();
}

#[cfg(test)]
mod video_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mp4_needs_a_video_track_and_complete_media() {
        assert_eq!(comfy::derive_content_type("clip.MP4"), ("video/mp4".into(), "mp4".into()));
        let clip = b"\0\0\0\x10ftypisom\0\0\0\0\0\0\0\x18moovhdlr\0\0\0\0\0\0\0\0vide\0\0\0\x09mdatx";
        assert!(is_mp4(clip));
        for n in 0..clip.len() {
            assert!(!is_mp4(&clip[..n]));
        }
        let mut audio = *clip;
        audio[36..40].copy_from_slice(b"soun");
        assert!(!is_mp4(&audio));
        assert!(!is_mp4(b"\0\0\0\x02ftypisom"));
        assert_eq!(audio_extension(b"RIFF1234WAVE"), Some("wav"));
        assert_eq!(audio_extension(b"OggS"), Some("ogg"));
        assert_eq!(audio_extension(clip), None);
    }

    fn prepare(params: serde_json::Value) -> Result<serde_json::Value, String> {
        let mut graph = json!({
            "out": {"class_type": "SaveVideo", "inputs": {"video": ["ref", 0]}},
            "ref": {"inputs": {"ref_images.ref_image_0": ["a", 0], "ref_images.ref_image_1": ["b", 0],
                "ref_videos.ref_video_0": ["v", 0], "ref_video_audios.ref_video_audio_0": ["v", 1],
                "length": ["count", 1]}},
            "count": {"inputs": {"values.a": ["v", 2], "values.b": ["v", 3]}},
            "a": {"inputs": {"image": ""}},
            "b": {"inputs": {"image": ""}},
            "v": {"inputs": {"video": ""}},
        });
        let config = serde_json::from_value(json!({
            "active": true, "file_name": "example", "exposed_fields": [
                {"original_node_id": "a", "original_field_name": "image", "exposed_as": "image1", "input_target": "comfy_upload"},
                {"original_node_id": "b", "original_field_name": "image", "exposed_as": "image2", "input_target": "comfy_upload"},
                {"original_node_id": "v", "original_field_name": "video", "exposed_as": "clip", "input_target": "video_upload"}
            ]
        })).unwrap();
        let mut request = serde_json::from_value(json!({"workflow": "example", "params": params})).unwrap();
        prepare_video_inputs(&mut graph, &config, &mut request)?;
        Ok(graph)
    }

    #[test]
    fn omit_optional_loader_and_all_its_links() {
        let graph = prepare(json!({"image1": "a"})).unwrap();
        assert!(graph.get("v").is_none() && graph.get("b").is_none());
        assert_eq!(graph["ref"]["inputs"], json!({"ref_images.ref_image_0": ["a", 0], "length": ["count", 1]}));
        assert_eq!(graph["count"]["inputs"], json!({}));
        let mixed = prepare(json!({"image1": "a", "clip": "v"})).unwrap();
        assert_eq!(mixed["ref"]["inputs"]["ref_video_audios.ref_video_audio_0"], json!(["v", 1]));
    }

    #[test]
    fn reject_empty_overflow_and_missing_slots() {
        for params in [json!({}), json!({"image1": " "}), json!({"clip": null}),
            json!({"image2": "b"}), json!({"clip": ["v"]}), json!({"image1": "a", "image3": "c"})] {
            assert!(prepare(params).is_err());
        }
    }
}

#[cfg(test)]
mod image_generation_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn image_server_options() {
        let options = Args::try_parse_from(["app", "--image-comfyui-url", "http://localhost:8188/",
            "--image-cleanup-input", "."]).unwrap();
        assert_eq!(options.image_comfyui_url.as_deref(), Some("http://localhost:8188"));
        assert!(Args::try_parse_from(["app", "--image-cleanup-input", "."]).is_err());
        assert!(Args::try_parse_from(["app", "--image-comfyui-url", "file:///tmp"]).is_err());
        assert!(Args::try_parse_from(["app"]).unwrap().image_comfyui_url.is_none());
    }

    #[test]
    fn defaults_use_one_image_and_workflow_dimensions() {
        let request: OpenAiImageRequest = serde_json::from_value(json!({"prompt": "teapot"})).unwrap();
        assert_eq!(request.image_count(), Ok(1));
        assert_eq!(request.dimensions(), Ok(None));
        let auto = OpenAiImageRequest { size: Some("auto".into()), ..request };
        assert_eq!(auto.dimensions(), Ok(None));
    }

    #[test]
    fn validate_image_count_and_dimensions() {
        let mut request: OpenAiImageRequest = serde_json::from_value(json!({
            "prompt": "teapot", "size": "2560x1440", "n": 10
        })).unwrap();
        assert_eq!(request.dimensions(), Ok(Some((2560, 1440))));
        assert_eq!(request.image_count(), Ok(10));
        for count in [-1, 0, 11] {
            request.n = Some(count);
            assert!(request.image_count().is_err());
        }
        for size in ["", "512", "0x512", "512x513", "512x512x2", "4096x4096", "4294967295x16"] {
            request.size = Some(size.into());
            assert!(request.dimensions().is_err(), "{size}");
        }
    }

    #[test]
    fn map_only_exposed_dimensions_and_preserve_defaults() {
        let fields: Vec<config::WorkflowFieldMap> = serde_json::from_value(json!([
            {"original_node_id": "a", "original_field_name": "text", "exposed_as": "prompt"},
            {"original_node_id": "a", "original_field_name": "w", "exposed_as": "width"},
            {"original_node_id": "b", "original_field_name": "h", "exposed_as": "height"}
        ])).unwrap();
        let mut workflow = json!({
            "a": {"inputs": {"text": "", "w": 512}},
            "b": {"inputs": {"h": 512, "batch_size": 1}},
            "c": {"inputs": {"width": 64, "height": 64}}
        });
        apply_generation_fields(&mut workflow, &fields, "teapot", None).unwrap();
        assert_eq!(workflow["a"]["inputs"], json!({"text": "teapot", "w": 512}));
        assert_eq!(workflow["b"]["inputs"]["h"], 512);

        let size = Some((768, 1024));
        apply_generation_fields(&mut workflow, &fields, "tea", size).unwrap();
        assert_eq!(workflow["a"]["inputs"], json!({"text": "tea", "w": 768}));
        assert_eq!(workflow["b"]["inputs"], json!({"h": 1024, "batch_size": 1}));
        assert_eq!(workflow["c"]["inputs"], json!({"width": 64, "height": 64}));
        assert!(apply_generation_fields(&mut workflow, &fields[..2], "", size).is_err());
        assert!(apply_generation_fields(&mut json!({}), &fields, "", size).is_err());
    }
}

#[cfg(test)]
mod image_input_tests {
    use super::*;

    #[test]
    fn test_inject_reference_images() {
        let mut wf = serde_json::json!({"prompt": {"class_type": "X", "inputs": {"prompt": ""}}});
        let cfg = crate::config::ImageInputsConfig {
            node_id: "prompt".into(),
            field_prefix: "images.image_".into(),
            max_images: None,
        };
        inject_reference_images(&mut wf, &cfg, &["a.png".into(), "b.png".into()]).unwrap();
        assert_eq!(wf["reference_1"]["class_type"], "LoadImage");
        assert_eq!(wf["reference_2"]["inputs"]["image"], "b.png");
        assert_eq!(wf["prompt"]["inputs"]["images.image_2"], serde_json::json!(["reference_2", 0]));

        let bad = crate::config::ImageInputsConfig { node_id: "nope".into(), ..cfg };
        assert!(inject_reference_images(&mut wf, &bad, &["a.png".into()]).is_err());
    }
}
