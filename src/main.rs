//! Tongs — a native Rust HTTP client.
//!
//! The binary is a thin egui shell over the library: it owns the workspace
//! document, renders the panels and forwards requests to the http thread.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use tongs::curl;
use tongs::http::{execute, spawn_engine, sync_request, Engine};
use tongs::graphql;
use tongs::mocks::{self, MockDocument, MockLogEntry, MockRoute};
use tongs::monitors::{self, Monitor, MonitorDocument, MonitorEvent};
use tongs::model::{
    new_id, ApiKeyLocation, Auth, Collection, EnvVar, GrantType, Job, Method, Reply, RequestKind,
    ResponseData, SavedRequest, WebViewMode,
};
use tongs::oauth;
use tongs::openapi;
use tongs::scripts::{self, TestResult};
use tongs::runner::{self, LastRun, RunRow, RunnerEvent};
use tongs::store::{self, Workspace};
use tongs::ws::{self, LogLine, WsCommand, WsEvent, WsStatus};
use tongs::{highlight, interp, postman};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestTab {
    Headers,
    Body,
    Auth,
    GraphQl,
    Ws,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarSection {
    Collections,
    History,
    Environment,
    Mocks,
    Monitors,
    Settings,
}

/// A deferred sidebar mutation, applied after the borrow of the workspace ends.
enum Action {
    NewCollection,
    DeleteCollection(usize),
    AddRequest(usize),
    DeleteRequest(usize, usize),
    SelectRequest(usize, usize),
    ReplayHistory(usize),
    RunCollection(usize),
}

fn method_color(method: Method) -> egui::Color32 {
    match method {
        Method::Get => egui::Color32::from_rgb(0x2e, 0xa0, 0x43),
        Method::Post => egui::Color32::from_rgb(0x1a, 0x73, 0xe8),
        Method::Put => egui::Color32::from_rgb(0xd9, 0x8a, 0x00),
        Method::Patch => egui::Color32::from_rgb(0x9b, 0x51, 0xe0),
        Method::Delete => egui::Color32::from_rgb(0xd9, 0x30, 0x25),
    }
}

fn status_color(status: u16) -> egui::Color32 {
    if status < 300 {
        egui::Color32::from_rgb(0x2e, 0xa0, 0x43)
    } else if status < 400 {
        egui::Color32::from_rgb(0x1a, 0x73, 0xe8)
    } else if status < 500 {
        egui::Color32::from_rgb(0xd9, 0x8a, 0x00)
    } else {
        egui::Color32::from_rgb(0xd9, 0x30, 0x25)
    }
}

/// Splits "Key: Value" lines into header pairs, ignoring blanks and comments.
fn parse_header_lines(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once(':')?;
            Some((key.trim().to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Renders headers back into the "Key: Value" text the editor uses.
fn headers_to_text(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Copies text to the system clipboard.
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|err| format!("clipboard unavailable: {err}"))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|err| format!("clipboard write failed: {err}"))
}

/// Pretty-prints a JSON body, leaving anything else untouched.
fn pretty_body(body: &str, content_type: Option<&str>) -> String {
    let looks_json = content_type
        .map(|value| value.to_ascii_lowercase().contains("json"))
        .unwrap_or(false)
        || body.trim_start().starts_with('{')
        || body.trim_start().starts_with('[');

    if looks_json {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
            if let Ok(pretty) = serde_json::to_string_pretty(&value) {
                return pretty;
            }
        }
    }

    body.to_string()
}

/// The editor state a sidebar selection loads into the main pane.
struct LoadedRequest {
    method: Method,
    url: String,
    headers_text: String,
    body: String,
    auth: Auth,
    timeout_secs: Option<u64>,
    insecure: bool,
    pre_request_script: String,
    post_response_script: String,
    kind: RequestKind,
    graphql_query: String,
    graphql_variables: String,
}

/// Maps one saved request onto the editor fields, so the click handler stays a
/// thin assignment and the mapping itself is testable without a UI.
fn load_request(request: &SavedRequest) -> LoadedRequest {
    LoadedRequest {
        method: request.method,
        url: request.url.clone(),
        headers_text: headers_to_text(&request.headers),
        body: request.body.clone(),
        auth: request.auth.clone(),
        timeout_secs: request.timeout_secs,
        insecure: request.insecure,
        pre_request_script: request.pre_request_script.clone(),
        post_response_script: request.post_response_script.clone(),
        kind: request.kind,
        graphql_query: request.graphql_query.clone(),
        graphql_variables: request.graphql_variables.clone(),
    }
}

/// Keeps the sidebar selection pointing at the same item after a collection is
/// removed, so deleting one collection does not silently deselect another.
fn selection_after_collection_removed(
    selected: Option<(usize, usize)>,
    removed: usize,
) -> Option<(usize, usize)> {
    match selected {
        Some((collection, _request)) if collection == removed => None,
        Some((collection, request)) if collection > removed => Some((collection - 1, request)),
        other => other,
    }
}

/// Same idea for a removed request inside one collection.
fn selection_after_request_removed(
    selected: Option<(usize, usize)>,
    collection: usize,
    removed: usize,
) -> Option<(usize, usize)> {
    match selected {
        Some((index, request)) if index == collection && request == removed => None,
        Some((index, request)) if index == collection && request > removed => {
            Some((index, request - 1))
        }
        other => other,
    }
}

struct Tongs {
    workspace: Workspace,
    interpolated_vars: HashMap<String, String>,

    method: Method,
    url: String,
    headers_text: String,
    body: String,
    auth: Auth,

    timeout_secs: Option<u64>,
    insecure: bool,

    tab: RequestTab,
    section: SidebarSection,
    selected: Option<(usize, usize)>,
    new_collection: String,
    import_path: String,
    notice: Option<String>,

    curl_open: bool,
    curl_text: String,

    kind: RequestKind,
    ws_commands: Option<tokio::sync::mpsc::UnboundedSender<WsCommand>>,
    ws_tx: Sender<WsEvent>,
    ws_rx: Receiver<WsEvent>,
    ws_log: std::collections::VecDeque<LogLine>,
    ws_status: WsStatus,
    ws_input: String,
    graphql_query: String,
    graphql_variables: String,
    introspection: Option<Result<String, String>>,
    introspection_pending: bool,
    introspection_tx: Sender<Result<String, String>>,
    introspection_rx: Receiver<Result<String, String>>,

    monitors: Vec<Monitor>,
    monitor_events_tx: Sender<MonitorEvent>,
    monitor_events_rx: Receiver<MonitorEvent>,
    monitor_results: HashMap<String, LastRun>,
    monitor_token: Option<tokio_util::sync::CancellationToken>,
    monitor_error: Option<String>,

    mock_routes: Vec<MockRoute>,
    mock_port: u16,
    mock_server: Option<tokio_util::sync::CancellationToken>,
    mock_running_port: Option<u16>,
    mock_routes_shared: Arc<Mutex<Vec<MockRoute>>>,
    mock_log: VecDeque<MockLogEntry>,
    mock_log_tx: Sender<MockLogEntry>,
    mock_log_rx: Receiver<MockLogEntry>,

    runner_open: bool,
    runner_collection: Option<usize>,
    runner_iterations: u32,
    runner_delay_ms: u64,
    runner_rows: Vec<RunRow>,
    runner_data: Vec<HashMap<String, String>>,
    runner_data_path: Option<String>,
    runner_data_error: Option<String>,
    runner_last: Option<LastRun>,
    runner_running: bool,
    runner_tx: Sender<RunnerEvent>,
    runner_rx: Receiver<RunnerEvent>,
    runner_stop: Arc<AtomicBool>,
    last_run: LastRun,

    pre_script: String,
    post_script: String,
    test_results: Vec<TestResult>,
    script_error: Option<String>,
    session_vars: HashMap<String, String>,

    oauth_tx: Sender<Result<oauth::Token, String>>,
    oauth_rx: Receiver<Result<oauth::Token, String>>,
    oauth_pending: bool,
    oauth_flow: Option<oauth::Flow>,
    oauth_code: String,

    engine: Engine,
    reply_rx: Receiver<Reply>,
    response: Option<ResponseData>,
    error: Option<String>,
    in_flight: bool,
    last_sent: Option<Job>,
    dirty: bool,
}

impl Tongs {
    fn new(engine: Engine, reply_rx: Receiver<Reply>) -> Self {
        let (oauth_tx, oauth_rx) = channel();
        let (runner_tx, runner_rx) = channel();
        let (introspection_tx, introspection_rx) = channel();
        let (ws_tx, ws_rx) = channel();
        let (mock_log_tx, mock_log_rx) = channel();
        let mocks: MockDocument = store::load_document(store::MOCKS_FILE);
        let (monitor_events_tx, monitor_events_rx) = channel();
        let monitors_document: MonitorDocument =
            store::load_document(store::MONITORS_FILE);
        let last_run: LastRun = store::load_document(store::LAST_RUN_FILE);

        let mut app = Self {
            workspace: Workspace::load(),
            interpolated_vars: HashMap::new(),
            method: Method::Get,
            url: "https://httpbin.org/get".to_string(),
            headers_text: String::new(),
            body: String::new(),
            auth: Auth::None,
            timeout_secs: None,
            insecure: false,
            tab: RequestTab::Headers,
            section: SidebarSection::Collections,
            selected: None,
            new_collection: String::new(),
            import_path: String::new(),
            notice: None,
            curl_open: false,
            curl_text: String::new(),
            kind: RequestKind::Http,
            ws_commands: None,
            ws_tx,
            ws_rx,
            ws_log: std::collections::VecDeque::new(),
            ws_status: WsStatus::Disconnected,
            ws_input: String::new(),
            graphql_query: String::new(),
            graphql_variables: String::new(),
            introspection: None,
            introspection_pending: false,
            introspection_tx,
            introspection_rx,
            monitors: monitors_document.monitors,
            monitor_events_tx,
            monitor_events_rx,
            monitor_results: HashMap::new(),
            monitor_token: None,
            monitor_error: None,
            mock_routes: mocks.routes,
            mock_port: mocks.port,
            mock_server: None,
            mock_running_port: None,
            mock_routes_shared: Arc::new(Mutex::new(Vec::new())),
            mock_log: VecDeque::new(),
            mock_log_tx,
            mock_log_rx,
            runner_open: false,
            runner_collection: None,
            runner_iterations: 1,
            runner_delay_ms: 0,
            runner_rows: Vec::new(),
            runner_data: Vec::new(),
            runner_data_path: None,
            runner_data_error: None,
            runner_last: None,
            runner_running: false,
            runner_tx,
            runner_rx,
            runner_stop: Arc::new(AtomicBool::new(false)),
            last_run,
            pre_script: String::new(),
            post_script: String::new(),
            test_results: Vec::new(),
            script_error: None,
            session_vars: HashMap::new(),
            oauth_tx,
            oauth_rx,
            oauth_pending: false,
            oauth_flow: None,
            oauth_code: String::new(),
            engine,
            reply_rx,
            response: None,
            error: None,
            in_flight: false,
            last_sent: None,
            dirty: false,
        };

        app.restart_monitors();
        app
    }

    fn persist(&mut self) {
        if let Err(err) = self.workspace.save() {
            self.notice = Some(format!("could not save workspace: {err}"));
        }

        let mocks = MockDocument {
            port: self.mock_port,
            routes: self.mock_routes.clone(),
        };
        if let Err(err) = store::save_document(store::MOCKS_FILE, &mocks) {
            self.notice = Some(format!("could not save mocks: {err}"));
        }

        let monitors = MonitorDocument {
            monitors: self.monitors.clone(),
        };
        if let Err(err) = store::save_document(store::MONITORS_FILE, &monitors) {
            self.notice = Some(format!("could not save monitors: {err}"));
        }
    }

    /// The environment variables plus anything this session's scripts set.
    fn vars(&self) -> HashMap<String, String> {
        let mut vars = self.interpolated_vars.clone();
        for (key, value) in &self.session_vars {
            vars.insert(key.clone(), value.clone());
        }
        vars
    }

    fn send(&mut self) {
        if self.url.trim().is_empty() {
            return;
        }

        self.test_results.clear();
        self.script_error = None;

        let raw_headers = parse_header_lines(&self.headers_text);
        let mut vars = self.vars();
        let mut headers_source = raw_headers.clone();

        if !self.pre_script.trim().is_empty() {
            let outcome = scripts::run(
                &self.pre_script,
                &scripts::ScriptRequest {
                    url: self.url.trim().to_string(),
                    method: self.method.as_str().to_string(),
                    headers: raw_headers,
                },
                None,
                &vars,
            );

            if let Some(err) = outcome.error {
                self.script_error = Some(format!("pre-request script: {err}"));
            }
            self.test_results.extend(outcome.tests);
            headers_source = outcome.headers;
            for key in &outcome.removed_variables {
                vars.remove(key);
                self.session_vars.remove(key);
            }
            for (key, value) in outcome.variables {
                vars.insert(key.clone(), value.clone());
                self.session_vars.insert(key, value);
            }
        }

        let url = interp::interpolate(self.url.trim(), &vars);
        if url.is_empty() {
            return;
        }

        let mut headers = headers_source
            .into_iter()
            .map(|(key, value)| {
                (
                    interp::interpolate(&key, &vars),
                    interp::interpolate(&value, &vars),
                )
            })
            .collect::<Vec<_>>();

        let body = match self.kind {
            RequestKind::GraphQl => {
                let query = interp::interpolate(&self.graphql_query, &vars);
                let variables = interp::interpolate(&self.graphql_variables, &vars);
                match graphql::body(&query, &variables) {
                    Ok(body) => {
                        graphql::ensure_content_type(&mut headers);
                        Some(body)
                    }
                    Err(err) => {
                        self.error = Some(format!("GraphQL: {err}"));
                        return;
                    }
                }
            }
            _ => {
                if self.body.trim().is_empty() {
                    None
                } else {
                    Some(interp::interpolate(&self.body, &vars))
                }
            }
        };

        let method = if self.kind == RequestKind::GraphQl {
            Method::Post
        } else {
            self.method
        };

        let proxy_url = if self.workspace.settings.server.enabled {
            let trimmed = self.workspace.settings.server.proxy_url.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        } else {
            None
        };

        let job = Job {
            method,
            url,
            headers,
            body,
            auth: interp::auth(&self.auth, &vars),
            timeout_secs: self.timeout_secs,
            insecure: self.insecure,
            proxy_url,
        };

        let missing = interp::unresolved_in_job(&job, &vars);
        self.notice = if missing.is_empty() {
            None
        } else {
            Some(format!("unresolved variable(s): {}", missing.join(", ")))
        };

        match self.engine.submit(job.clone()) {
            Ok(()) => {
                self.in_flight = true;
                self.error = None;
                self.last_sent = Some(job);
            }
            Err(_) => self.error = Some("the http engine is no longer running".to_string()),
        }
    }

    /// Writes the editor state back into the request currently selected in the
    /// sidebar, so loading a request is not one-way.
    fn save_selected(&mut self) {
        let Some((collection_index, request_index)) = self.selected else {
            self.notice = Some("select a request in the sidebar first".to_string());
            return;
        };

        let headers = parse_header_lines(&self.headers_text);
        let Some(request) = self
            .workspace
            .collections
            .get_mut(collection_index)
            .and_then(|collection| collection.requests.get_mut(request_index))
        else {
            self.notice = Some("that request no longer exists".to_string());
            return;
        };

        request.method = self.method;
        request.url = self.url.clone();
        request.headers = headers;
        request.body = self.body.clone();
        request.auth = self.auth.clone();
        request.timeout_secs = self.timeout_secs;
        request.insecure = self.insecure;
        request.pre_request_script = self.pre_script.clone();
        request.post_response_script = self.post_script.clone();
        request.kind = self.kind;
        request.graphql_query = self.graphql_query.clone();
        request.graphql_variables = self.graphql_variables.clone();

        self.dirty = true;
        self.notice = Some("saved".to_string());
    }

    fn drain_replies(&mut self) {
        while let Ok(reply) = self.reply_rx.try_recv() {
            self.in_flight = false;
            match reply.result {
                Ok(data) => {
                    if let Some(job) = self.last_sent.clone() {
                        self.workspace.record(job.method, job.url, Some(data.status));
                        self.dirty = true;
                    }

                    if !self.post_script.trim().is_empty() {
                        let request = self
                            .last_sent
                            .as_ref()
                            .map(|job| scripts::ScriptRequest {
                                url: job.url.clone(),
                                method: job.method.as_str().to_string(),
                                headers: job.headers.clone(),
                            })
                            .unwrap_or_default();

                        let response = scripts::ScriptResponse {
                            code: data.status,
                            headers: data.headers.clone(),
                            body: data.body.clone(),
                            time_ms: data.elapsed.as_millis(),
                        };

                        let vars = self.vars();
                        let outcome = scripts::run(&self.post_script, &request, Some(&response), &vars);

                        if let Some(err) = outcome.error {
                            self.script_error = Some(format!("post-response script: {err}"));
                        }
                        self.test_results.extend(outcome.tests);
                        for key in &outcome.removed_variables {
                            self.session_vars.remove(key);
                        }
                        for (key, value) in outcome.variables {
                            self.session_vars.insert(key, value);
                        }
                    }

                    self.response = Some(data);
                    self.error = None;
                }
                Err(err) => {
                    if let Some(job) = self.last_sent.clone() {
                        self.workspace.record(job.method, job.url, None);
                        self.dirty = true;
                    }
                    self.response = None;
                    self.error = Some(err);
                }
            }
        }
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            egui::CollapsingHeader::new(egui::RichText::new("Pre-request script").weak())
                .id_salt("pre_script_header")
                .default_open(false)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.pre_script)
                            .code_editor()
                            .desired_rows(4)
                            .desired_width(f32::INFINITY)
                            .hint_text("pm.variables.set('key', 'value');"),
                    );
                    ui.label(
                        egui::RichText::new(
                            "pm.variables get/set · pm.request.url, method, headers, setHeader",
                        )
                        .weak()
                        .small(),
                    );
                });

            ui.horizontal(|ui| {
                ui.add_space(4.0);

                ui.add_enabled_ui(self.kind == RequestKind::Http, |ui| {
                egui::ComboBox::from_id_salt("method_dropdown")
                    .selected_text(
                        egui::RichText::new(self.method.as_str())
                            .color(method_color(self.method))
                            .strong(),
                    )
                    .width(88.0)
                    .show_ui(ui, |ui| {
                        for method in Method::ALL {
                            ui.selectable_value(
                                &mut self.method,
                                method,
                                egui::RichText::new(method.as_str()).color(method_color(method)),
                            );
                        }
                    });
                });

                let url_edit = ui.add(
                    egui::TextEdit::singleline(&mut self.url)
                        .hint_text("https://httpbin.org/get")
                        .desired_width((ui.available_width() - 108.0).max(120.0))
                        .clip_text(true)
                        .font(egui::TextStyle::Monospace),
                );

                let submitted =
                    url_edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                let ws_mode = self.kind == RequestKind::WebSocket;
                let connected = self.ws_status == WsStatus::Connected;
                let can_send = !self.url.trim().is_empty()
                    && (ws_mode || !self.in_flight);
                let label = if ws_mode {
                    if connected {
                        "Disconnect"
                    } else {
                        "Connect"
                    }
                } else if self.in_flight {
                    "Sending\u{2026}"
                } else {
                    "Send"
                };
                let clicked = ui
                    .add_enabled(can_send, egui::Button::new(label))
                    .clicked();

                if (clicked || submitted) && can_send {
                    if ws_mode {
                        if connected {
                            self.ws_disconnect();
                        } else {
                            self.ws_connect();
                        }
                    } else {
                        self.send();
                    }
                }
            });
            ui.add_space(4.0);
        });
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        let mut workspace = std::mem::take(&mut self.workspace);
        let mut actions: Vec<Action> = Vec::new();
        let mut dirty = false;
        let mut import_openapi = false;

        egui::SidePanel::left("sidebar")
            .default_width(300.0)
            .min_width(220.0)
            .max_width(380.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .selectable_label(self.section == SidebarSection::Collections, "Collections")
                        .clicked()
                    {
                        self.section = SidebarSection::Collections;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::History, "History")
                        .clicked()
                    {
                        self.section = SidebarSection::History;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::Environment, "Env")
                        .clicked()
                    {
                        self.section = SidebarSection::Environment;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::Mocks, "Mocks")
                        .clicked()
                    {
                        self.section = SidebarSection::Mocks;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::Monitors, "Monitors")
                        .clicked()
                    {
                        self.section = SidebarSection::Monitors;
                    }
                    if ui
                        .selectable_label(self.section == SidebarSection::Settings, "BYO")
                        .clicked()
                    {
                        self.section = SidebarSection::Settings;
                    }
                });
                ui.separator();

                match self.section {
                    SidebarSection::Collections => {
                        ui.horizontal(|ui| {
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut self.new_collection)
                                    .hint_text("New collection")
                                    .desired_width(ui.available_width() - 34.0),
                            );
                            let submit = response.lost_focus()
                                && ui.input(|input| input.key_pressed(egui::Key::Enter));
                            if ui.button("+").clicked() || submit {
                                actions.push(Action::NewCollection);
                            }
                        });
                        ui.add_space(4.0);

                        if workspace.collections.is_empty() {
                            ui.add_space(6.0);
                            ui.label(egui::RichText::new("No collections yet.").weak());
                            ui.label(
                                egui::RichText::new(
                                    "Type a name above, then press + or Enter to create one.",
                                )
                                .weak(),
                            );
                            ui.add_space(6.0);
                        }

                        egui::ScrollArea::vertical()
                            .id_salt("collections_scroll")
                            .max_height((ui.available_height() - 120.0).max(80.0))
                            .show(ui, |ui| {
                                for (collection_index, collection) in
                                    workspace.collections.iter_mut().enumerate()
                                {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .small_button("\u{25b6}")
                                            .on_hover_text("Run this collection")
                                            .clicked()
                                        {
                                            actions.push(Action::RunCollection(collection_index));
                                        }
                                        if ui.small_button("+").on_hover_text("Add request").clicked()
                                        {
                                            actions.push(Action::AddRequest(collection_index));
                                        }
                                        let name_edit = ui.add(
                                            egui::TextEdit::singleline(&mut collection.name)
                                                .desired_width(ui.available_width() - 52.0),
                                        );
                                        if name_edit.changed() {
                                            dirty = true;
                                        }
                                        if ui.small_button("x").on_hover_text("Delete").clicked() {
                                            actions.push(Action::DeleteCollection(collection_index));
                                        }
                                    });

                                    ui.indent(("requests", collection_index), |ui| {
                                        for (request_index, request) in
                                            collection.requests.iter_mut().enumerate()
                                        {
                                            ui.horizontal(|ui| {
                                                let selected = self.selected
                                                    == Some((collection_index, request_index));
                                                let label = egui::RichText::new(format!(
                                                    "{}  {}",
                                                    request.method.as_str(),
                                                    if request.name.is_empty() {
                                                        &request.url
                                                    } else {
                                                        &request.name
                                                    }
                                                ))
                                                .color(method_color(request.method));
                                                if ui.selectable_label(selected, label).clicked() {
                                                    actions.push(Action::SelectRequest(
                                                        collection_index,
                                                        request_index,
                                                    ));
                                                }
                                                if ui.small_button("x").clicked() {
                                                    actions.push(Action::DeleteRequest(
                                                        collection_index,
                                                        request_index,
                                                    ));
                                                }
                                            });
                                        }
                                    });
                                    ui.separator();
                                }
                            });

                        ui.add_space(4.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui
                                .button("Import cURL")
                                .on_hover_text("Paste a curl command and turn it into a request")
                                .clicked()
                            {
                                self.curl_open = true;
                            }
                            if ui
                                .button("Import OpenAPI")
                                .on_hover_text("Generate requests from an OpenAPI 3 document")
                                .clicked()
                            {
                                import_openapi = true;
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("Import Postman collection").weak());
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.import_path)
                                    .hint_text("C:\\path\\to\\collection.json")
                                    .desired_width((ui.available_width() - 140.0).max(80.0)),
                            );
                            if ui.button("Import").clicked() {
                                self.import(&mut workspace);
                                dirty = true;
                            }
                            if ui.button("Import cURL").clicked() {
                                self.curl_open = true;
                            }
                        });
                    }
                    SidebarSection::History => {
                        let mut replay = None;
                        egui::ScrollArea::vertical()
                            .id_salt("history_scroll")
                            .show(ui, |ui| {
                                if workspace.history.is_empty() {
                                    ui.label(egui::RichText::new("No requests yet.").weak());
                                }
                                for (index, entry) in workspace.history.iter().enumerate() {
                                    let status = entry
                                        .status
                                        .map(|code| format!("{code}"))
                                        .unwrap_or_else(|| "err".to_string());
                                    let color = entry
                                        .status
                                        .map(status_color)
                                        .unwrap_or(egui::Color32::from_rgb(0xd9, 0x30, 0x25));
                                    let label = egui::RichText::new(format!(
                                        "{} {} · {}",
                                        entry.method.as_str(),
                                        status,
                                        entry.url
                                    ))
                                    .color(color);
                                    if ui.selectable_label(false, label).clicked() {
                                        replay = Some(index);
                                    }
                                }
                            });
                        if let Some(index) = replay {
                            actions.push(Action::ReplayHistory(index));
                        }
                    }
                    SidebarSection::Monitors => {
                        let mut changed = false;
                        let mut run_now = None;
                        let mut remove = None;

                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Monitors").strong());
                            if ui.small_button("+ monitor").clicked() {
                                let collection_id = workspace
                                    .collections
                                    .first()
                                    .map(|collection| collection.id.clone())
                                    .unwrap_or_default();
                                self.monitors.push(Monitor {
                                    collection_id,
                                    ..Monitor::default()
                                });
                                changed = true;
                                dirty = true;
                            }
                        });

                        if let Some(error) = &self.monitor_error {
                            ui.label(
                                egui::RichText::new(error)
                                    .color(egui::Color32::from_rgb(0xd9, 0x30, 0x25)),
                            );
                        }

                        egui::ScrollArea::vertical()
                            .id_salt("monitors_scroll")
                            .max_height(260.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if self.monitors.is_empty() {
                                    ui.label(
                                        egui::RichText::new(
                                            "No monitors yet — add one and pick a collection.",
                                        )
                                        .weak(),
                                    );
                                }

                                for (index, monitor) in self.monitors.iter_mut().enumerate() {
                                    ui.horizontal(|ui| {
                                        if ui.checkbox(&mut monitor.enabled, "").changed() {
                                            changed = true;
                                        }
                                        if ui
                                            .add(
                                                egui::TextEdit::singleline(&mut monitor.name)
                                                    .hint_text("name")
                                                    .desired_width(
                                                        (ui.available_width() - 40.0).max(60.0),
                                                    ),
                                            )
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                        if ui.small_button("x").clicked() {
                                            remove = Some(index);
                                        }
                                    });

                                    ui.indent(("monitor_settings", index), |ui| {
                                        ui.horizontal(|ui| {
                                            let label = workspace
                                                .collections
                                                .iter()
                                                .find(|collection| {
                                                    collection.id == monitor.collection_id
                                                })
                                                .map(|collection| collection.name.clone())
                                                .unwrap_or_else(|| "missing collection".to_string());

                                            egui::ComboBox::from_id_salt(("monitor_collection", index))
                                                .selected_text(label)
                                                .width(150.0)
                                                .show_ui(ui, |ui| {
                                                    for collection in &workspace.collections {
                                                        if ui
                                                            .selectable_value(
                                                                &mut monitor.collection_id,
                                                                collection.id.clone(),
                                                                collection.name.clone(),
                                                            )
                                                            .changed()
                                                        {
                                                            changed = true;
                                                        }
                                                    }
                                                });

                                            ui.label("every");
                                            if ui
                                                .add(
                                                    egui::DragValue::new(
                                                        &mut monitor.interval_minutes,
                                                    )
                                                    .range(1..=1440)
                                                    .suffix(" min"),
                                                )
                                                .changed()
                                            {
                                                changed = true;
                                            }

                                            if ui.small_button("Run now").clicked() {
                                                run_now = Some(index);
                                            }
                                        });

                                        if let Some(run) = self.monitor_results.get(&monitor.id) {
                                            let failed = run.failed();
                                            let color = if failed > 0 {
                                                egui::Color32::from_rgb(0xd9, 0x30, 0x25)
                                            } else {
                                                egui::Color32::from_rgb(0x2e, 0xa0, 0x43)
                                            };
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "last run: {} passed, {} failed",
                                                    run.passed(),
                                                    failed
                                                ))
                                                .color(color)
                                                .small(),
                                            );
                                        }
                                    });
                                    ui.separator();
                                }

                                if let Some(index) = remove {
                                    self.monitors.remove(index);
                                }
                            });

                        if changed || remove.is_some() {
                            self.dirty = true;
                            self.restart_monitors();
                        }
                        if let Some(index) = run_now {
                            self.run_monitor_now(index);
                        }
                    }
                    SidebarSection::Mocks => {
                        let mut start = false;
                        let mut stop = false;
                        let mut changed = false;

                        ui.label(egui::RichText::new("Mock server").strong());
                        ui.horizontal(|ui| {
                            ui.label("Port");
                            ui.add_enabled(
                                self.mock_server.is_none(),
                                egui::DragValue::new(&mut self.mock_port).range(1024..=65535),
                            );
                            if self.mock_server.is_some() {
                                if ui.button("Stop").clicked() {
                                    stop = true;
                                }
                            } else if ui.button("Start Server").clicked() {
                                start = true;
                            }
                        });

                        match (self.mock_server.is_some(), self.mock_running_port) {
                            (true, Some(port)) => {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "listening on http://127.0.0.1:{port}"
                                    ))
                                    .color(egui::Color32::from_rgb(0x2e, 0xa0, 0x43)),
                                );
                            }
                            _ => {
                                ui.label(egui::RichText::new("stopped").weak());
                            }
                        };

                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Routes").weak());
                            if ui.small_button("+ route").clicked() {
                                self.mock_routes.push(MockRoute::default());
                                changed = true;
                            }
                        });

                        let mut remove = None;
                        egui::ScrollArea::vertical()
                            .id_salt("mock_routes_scroll")
                            .max_height(230.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if self.mock_routes.is_empty() {
                                    ui.label(
                                        egui::RichText::new(
                                            "No routes yet — add one, then press Start Server.",
                                        )
                                        .weak(),
                                    );
                                }

                                for (index, route) in self.mock_routes.iter_mut().enumerate() {
                                    ui.horizontal(|ui| {
                                        egui::ComboBox::from_id_salt(("mock_method", index))
                                            .width(78.0)
                                            .selected_text(
                                                egui::RichText::new(route.method.as_str())
                                                    .color(method_color(route.method)),
                                            )
                                            .show_ui(ui, |ui| {
                                                for method in Method::ALL {
                                                    if ui
                                                        .selectable_value(
                                                            &mut route.method,
                                                            method,
                                                            method.as_str(),
                                                        )
                                                        .changed()
                                                    {
                                                        changed = true;
                                                    }
                                                }
                                            });

                                        if ui
                                            .add(
                                                egui::TextEdit::singleline(&mut route.path)
                                                    .hint_text("/users/:id")
                                                    .desired_width(
                                                        (ui.available_width() - 100.0).max(60.0),
                                                    ),
                                            )
                                            .changed()
                                        {
                                            changed = true;
                                        }

                                        if ui
                                            .add(
                                                egui::DragValue::new(&mut route.status)
                                                    .range(100..=599),
                                            )
                                            .changed()
                                        {
                                            changed = true;
                                        }

                                        if ui.small_button("x").clicked() {
                                            remove = Some(index);
                                        }
                                    });

                                    egui::CollapsingHeader::new("response")
                                        .id_salt(("mock_response", index))
                                        .default_open(false)
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.label("delay");
                                                if ui
                                                    .add(
                                                        egui::DragValue::new(&mut route.delay_ms)
                                                            .range(0..=60_000)
                                                            .suffix(" ms"),
                                                    )
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            });

                                            ui.label(
                                                egui::RichText::new("Headers: Key: Value per line")
                                                    .weak(),
                                            );
                                            let mut headers = headers_to_text(&route.headers);
                                            if ui
                                                .add(
                                                    egui::TextEdit::multiline(&mut headers)
                                                        .code_editor()
                                                        .desired_rows(2)
                                                        .desired_width(f32::INFINITY),
                                                )
                                                .changed()
                                            {
                                                route.headers = parse_header_lines(&headers);
                                                changed = true;
                                            }

                                            ui.label(egui::RichText::new("Body").weak());
                                            if ui
                                                .add(
                                                    egui::TextEdit::multiline(&mut route.body)
                                                        .code_editor()
                                                        .desired_rows(3)
                                                        .desired_width(f32::INFINITY),
                                                )
                                                .changed()
                                            {
                                                changed = true;
                                            }
                                        });
                                }

                                if let Some(index) = remove {
                                    self.mock_routes.remove(index);
                                }
                            });

                        if changed || remove.is_some() {
                            self.dirty = true;
                            self.sync_mock_routes();
                        }

                        ui.separator();
                        ui.label(
                            egui::RichText::new(format!(
                                "Incoming requests ({})",
                                self.mock_log.len()
                            ))
                            .weak(),
                        );
                        egui::ScrollArea::vertical()
                            .id_salt("mock_log_scroll")
                            .max_height(150.0)
                            .stick_to_bottom(true)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if self.mock_log.is_empty() {
                                    ui.label(egui::RichText::new("Nothing yet.").weak());
                                }
                                for entry in &self.mock_log {
                                    let color = if entry.matched {
                                        egui::Color32::from_rgb(0x2e, 0xa0, 0x43)
                                    } else {
                                        egui::Color32::from_rgb(0xd9, 0x30, 0x25)
                                    };
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} {} \u{2192} {}",
                                            entry.method, entry.path, entry.status
                                        ))
                                        .monospace()
                                        .color(color),
                                    );
                                }
                            });

                        if start {
                            self.start_mock_server();
                        }
                        if stop {
                            self.stop_mock_server();
                        }
                    }
                    SidebarSection::Environment => {
                        ui.label(egui::RichText::new("Variables ({{name}})").weak());
                        ui.add_space(4.0);
                        let mut env = std::mem::take(&mut workspace.environment);
                        egui::ScrollArea::vertical()
                            .id_salt("env_scroll")
                            .show(ui, |ui| {
                                egui::Grid::new("env_grid")
                                    .num_columns(3)
                                    .striped(true)
                                    .show(ui, |ui| {
                                        let mut changed = false;
                                        for var in env.vars.iter_mut() {
                                            changed |= ui.checkbox(&mut var.enabled, "").changed();
                                            changed |= ui
                                                .add(
                                                    egui::TextEdit::singleline(&mut var.key)
                                                        .hint_text("key")
                                                        .desired_width(90.0),
                                                )
                                                .changed();
                                            changed |= ui
                                                .add(
                                                    egui::TextEdit::singleline(&mut var.value)
                                                        .hint_text("value")
                                                        .desired_width(110.0),
                                                )
                                                .changed();
                                            ui.end_row();
                                        }
                                        if changed {
                                            dirty = true;
                                        }
                                    });
                                ui.horizontal(|ui| {
                                    if ui.button("+ var").clicked() {
                                        env.vars.push(EnvVar::default());
                                        dirty = true;
                                    }
                                    if ui.button("- last").clicked() {
                                        env.vars.pop();
                                        dirty = true;
                                    }
                                });
                            });
                        workspace.environment = env;
                    }
                    SidebarSection::Settings => {
                        let mut settings = workspace.settings.clone();
                        let mut test_webview = false;
                        let mut push_cloud = false;
                        let mut pull_cloud = false;

                        egui::ScrollArea::vertical()
                            .id_salt("settings_scroll")
                            .show(ui, |ui| {
                                ui.strong("BYO Cloud (Workspace Sync)");
                                dirty |= ui
                                    .checkbox(&mut settings.cloud.enabled, "Enable cloud sync")
                                    .changed();
                                ui.label(egui::RichText::new("Endpoint URL").weak());
                                dirty |= ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut settings.cloud.endpoint_url,
                                        )
                                        .hint_text("https://sync.example.com/workspace")
                                        .desired_width(ui.available_width() - 16.0),
                                    )
                                    .changed();
                                ui.label(egui::RichText::new("Bearer Token").weak());
                                dirty |= ui
                                    .add(
                                        egui::TextEdit::singleline(&mut settings.cloud.auth_token)
                                            .password(true)
                                            .hint_text("optional token")
                                            .desired_width(ui.available_width() - 16.0),
                                    )
                                    .changed();
                                ui.horizontal(|ui| {
                                    let ready = settings.cloud.enabled
                                        && !settings.cloud.endpoint_url.trim().is_empty();
                                    if ui
                                        .add_enabled(ready, egui::Button::new("Push"))
                                        .clicked()
                                    {
                                        push_cloud = true;
                                    }
                                    if ui
                                        .add_enabled(ready, egui::Button::new("Pull"))
                                        .clicked()
                                    {
                                        pull_cloud = true;
                                    }
                                });

                                ui.add_space(6.0);
                                ui.separator();
                                ui.strong("BYO Server (Proxy / Local)");
                                dirty |= ui
                                    .checkbox(
                                        &mut settings.server.enabled,
                                        "Route HTTP via custom proxy",
                                    )
                                    .changed();
                                ui.label(egui::RichText::new("Proxy URL").weak());
                                dirty |= ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut settings.server.proxy_url,
                                        )
                                        .hint_text("http://127.0.0.1:8080")
                                        .desired_width(ui.available_width() - 16.0),
                                    )
                                    .changed();
                                ui.horizontal(|ui| {
                                    ui.label("Local server port:");
                                    dirty |= ui
                                        .add(
                                            egui::DragValue::new(&mut settings.server.local_port)
                                                .range(1024..=65535),
                                        )
                                        .changed();
                                });

                                ui.add_space(6.0);
                                ui.separator();
                                ui.strong("BYO WebView");
                                ui.horizontal(|ui| {
                                    dirty |= ui
                                        .selectable_value(
                                            &mut settings.webview.mode,
                                            WebViewMode::SystemBrowser,
                                            "System",
                                        )
                                        .changed();
                                    dirty |= ui
                                        .selectable_value(
                                            &mut settings.webview.mode,
                                            WebViewMode::CustomExecutable,
                                            "Custom",
                                        )
                                        .changed();
                                    dirty |= ui
                                        .selectable_value(
                                            &mut settings.webview.mode,
                                            WebViewMode::Disabled,
                                            "Off",
                                        )
                                        .changed();
                                });
                                if settings.webview.mode == WebViewMode::CustomExecutable {
                                    ui.label(egui::RichText::new("Executable path").weak());
                                    dirty |= ui
                                        .add(
                                            egui::TextEdit::singleline(
                                                &mut settings.webview.executable_path,
                                            )
                                            .hint_text("msedge.exe")
                                            .desired_width(ui.available_width() - 16.0),
                                        )
                                        .changed();
                                    ui.label(egui::RichText::new("Args ({url} placeholder)").weak());
                                    dirty |= ui
                                        .add(
                                            egui::TextEdit::singleline(
                                                &mut settings.webview.extra_args,
                                            )
                                            .hint_text("--app={url}")
                                            .desired_width(ui.available_width() - 16.0),
                                        )
                                        .changed();
                                }
                                if ui.button("Open current URL in WebView").clicked() {
                                    test_webview = true;
                                }
                            });

                        workspace.settings = settings;
                        if test_webview {
                            let target = self.url.trim().to_string();
                            self.open_in_webview(&workspace.settings.webview, &target);
                        }
                        if push_cloud {
                            self.cloud_push(&workspace);
                        }
                        if pull_cloud {
                            self.cloud_pull(&mut workspace);
                            dirty = true;
                        }
                    }
                }
            });

        self.workspace = workspace;
        self.dirty |= dirty;

        if import_openapi {
            self.import_openapi();
        }

        for action in actions {
            match action {
                Action::NewCollection => {
                    let name = if self.new_collection.trim().is_empty() {
                        "New collection".to_string()
                    } else {
                        self.new_collection.trim().to_string()
                    };
                    self.workspace.collections.push(Collection {
                        id: new_id("col"),
                        name,
                        requests: Vec::new(),
                    });
                    self.new_collection.clear();
                    self.dirty = true;
                }
                Action::DeleteCollection(index) => {
                    if index < self.workspace.collections.len() {
                        self.workspace.collections.remove(index);
                        self.selected = selection_after_collection_removed(self.selected, index);
                        self.dirty = true;
                    }
                }
                Action::AddRequest(collection_index) => {
                    if let Some(collection) = self.workspace.collections.get_mut(collection_index) {
                        let request = SavedRequest {
                            id: new_id("req"),
                            // Empty name falls back to the URL in the sidebar, which
                            // keeps several new requests distinguishable.
                            name: String::new(),
                            method: self.method,
                            url: self.url.clone(),
                            headers: parse_header_lines(&self.headers_text),
                            body: self.body.clone(),
                            auth: self.auth.clone(),
                            timeout_secs: self.timeout_secs,
                            insecure: self.insecure,
                            pre_request_script: self.pre_script.clone(),
                            post_response_script: self.post_script.clone(),
                            kind: self.kind,
                            graphql_query: self.graphql_query.clone(),
                            graphql_variables: self.graphql_variables.clone(),
                        };
                        collection.requests.push(request);
                        let index = collection.requests.len() - 1;
                        self.selected = Some((collection_index, index));
                        self.dirty = true;
                    }
                }
                Action::DeleteRequest(collection_index, request_index) => {
                    if let Some(collection) = self.workspace.collections.get_mut(collection_index) {
                        if request_index < collection.requests.len() {
                            collection.requests.remove(request_index);
                            self.selected = selection_after_request_removed(
                                self.selected,
                                collection_index,
                                request_index,
                            );
                            self.dirty = true;
                        }
                    }
                }
                Action::SelectRequest(collection_index, request_index) => {
                    let loaded = self
                        .workspace
                        .collections
                        .get(collection_index)
                        .and_then(|collection| collection.requests.get(request_index))
                        .map(load_request);

                    if let Some(loaded) = loaded {
                        self.method = loaded.method;
                        self.url = loaded.url;
                        self.headers_text = loaded.headers_text;
                        self.body = loaded.body;
                        self.auth = loaded.auth;
                        self.timeout_secs = loaded.timeout_secs;
                        self.insecure = loaded.insecure;
                        self.pre_script = loaded.pre_request_script;
                        self.post_script = loaded.post_response_script;
                        self.kind = loaded.kind;
                        self.graphql_query = loaded.graphql_query;
                        self.graphql_variables = loaded.graphql_variables;
                        self.tab = match loaded.kind {
                            RequestKind::GraphQl => RequestTab::GraphQl,
                            RequestKind::WebSocket => RequestTab::Ws,
                            RequestKind::Http => self.tab,
                        };
                        self.selected = Some((collection_index, request_index));
                    }
                }
                Action::RunCollection(index) => {
                    if self.workspace.collections.get(index).is_some() {
                        self.runner_open = true;
                        self.runner_collection = Some(index);
                        self.runner_rows.clear();
                        self.runner_last = None;
                    }
                }
                Action::ReplayHistory(index) => {
                    if let Some(entry) = self.workspace.history.get(index) {
                        self.method = entry.method;
                        self.url = entry.url.clone();
                    }
                }
            }
        }
    }

    fn import(&mut self, workspace: &mut Workspace) {
        let path = self.import_path.trim().to_string();
        if path.is_empty() {
            self.notice = Some("enter a path to a Postman collection .json".to_string());
            return;
        }

        match read_bounded_file(std::path::Path::new(&path), MAX_IMPORT_BYTES) {
            Ok(text) => match postman::parse_collection(&text) {
                Ok(mut collections) => {
                    let count = collections.len();
                    workspace.collections.append(&mut collections);
                    self.notice = Some(format!("imported {count} collection(s) from {path}"));
                }
                Err(err) => self.notice = Some(format!("import failed: {err}")),
            },
            Err(err) => self.notice = Some(format!("cannot read {path}: {err}")),
        }
    }

    /// Applies a parsed command line to the editor and saves it to a collection
    /// named `cURL`, so an import is not lost when the app closes.
    fn import_curl(&mut self) {
        let parsed = match curl::parse(&self.curl_text) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.notice = Some(format!("cURL import failed: {err}"));
                return;
            }
        };

        self.method = parsed.method;
        self.url = parsed.url.clone();
        self.headers_text = headers_to_text(&parsed.headers);
        self.body = parsed.body.clone().unwrap_or_default();
        self.auth = parsed.auth.clone();
        self.timeout_secs = parsed.timeout_secs;
        self.insecure = parsed.insecure;

        let request = SavedRequest {
            id: new_id("req"),
            name: String::new(),
            method: parsed.method,
            url: parsed.url.clone(),
            headers: parsed.headers,
            body: parsed.body.unwrap_or_default(),
            auth: parsed.auth,
            timeout_secs: parsed.timeout_secs,
            insecure: parsed.insecure,
            pre_request_script: self.pre_script.clone(),
            post_response_script: self.post_script.clone(),
            kind: self.kind,
            graphql_query: self.graphql_query.clone(),
            graphql_variables: self.graphql_variables.clone(),
        };

        let collection_index = match self
            .workspace
            .collections
            .iter()
            .position(|collection| collection.name == "cURL")
        {
            Some(index) => index,
            None => {
                self.workspace.collections.push(Collection {
                    id: new_id("col"),
                    name: "cURL".to_string(),
                    requests: Vec::new(),
                });
                self.workspace.collections.len() - 1
            }
        };

        self.workspace.collections[collection_index]
            .requests
            .push(request);
        let request_index = self.workspace.collections[collection_index].requests.len() - 1;

        self.selected = Some((collection_index, request_index));
        self.section = SidebarSection::Collections;
        self.curl_open = false;
        self.curl_text.clear();
        self.dirty = true;
        self.notice = Some(format!("imported request for {}", self.url));
    }

    /// Copies the request currently in the editor as a shell command.
    fn export_curl(&mut self) {
        let headers = parse_header_lines(&self.headers_text);
        let body = if self.body.trim().is_empty() {
            None
        } else {
            Some(self.body.as_str())
        };

        let command = curl::format(
            self.method,
            self.url.trim(),
            &headers,
            body,
            &self.auth,
            self.timeout_secs,
            self.insecure,
        );

        self.notice = Some(match copy_to_clipboard(&command) {
            Ok(()) => "request copied to the clipboard as a shell command".to_string(),
            Err(err) => err,
        });
    }

    fn curl_modal(&mut self, ctx: &egui::Context) {
        if !self.curl_open {
            return;
        }

        let mut open = true;
        let mut close = false;
        egui::Window::new("Import cURL")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .default_width(560.0)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(
                        "Paste a command line. -X, -H, -d/--data/--data-raw, --json, -u, \
                         --max-time and -k are understood; other flags are ignored.",
                    )
                    .weak(),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut self.curl_text)
                        .code_editor()
                        .desired_rows(8)
                        .desired_width(540.0)
                        .hint_text(
                            "curl 'https://httpbin.org/post' -H 'Accept: application/json' -d '{}'",
                        ),
                );
                ui.horizontal(|ui| {
                    if ui.button("Import").clicked() {
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        self.curl_open = false;
                    }
                });
            });

        if close {
            self.import_curl();
        } else if !open {
            self.curl_open = false;
        }
    }

    /// Picks an OpenAPI document and appends one collection per tag.
    fn import_openapi(&mut self) {
        let picked = rfd::FileDialog::new()
            .add_filter("OpenAPI documents", &["json", "yaml", "yml"])
            .pick_file();

        let Some(path) = picked else {
            return;
        };

        let text = match read_bounded_file(&path, MAX_IMPORT_BYTES) {
            Ok(text) => text,
            Err(err) => {
                self.notice = Some(format!("cannot read {}: {err}", path.display()));
                return;
            }
        };

        let yaml = path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| value.eq_ignore_ascii_case("yaml") || value.eq_ignore_ascii_case("yml"))
            .unwrap_or(false);

        match openapi::parse_document(&text, yaml) {
            Ok(document) => {
                let mut collections = openapi::to_collections(&document);
                let summary = openapi::summary(&collections);
                if collections.is_empty() {
                    self.notice = Some("that document has no operations to import".to_string());
                    return;
                }

                self.workspace.collections.append(&mut collections);
                self.dirty = true;
                self.notice = Some(summary);
            }
            Err(err) => self.notice = Some(format!("OpenAPI import failed: {err}")),
        }
    }

    /// Opens a picker for a CSV or JSON data file and loads its rows.
    fn pick_runner_data(&mut self) {
        let picked = rfd::FileDialog::new()
            .add_filter("Data files", &["csv", "json"])
            .pick_file();

        let Some(path) = picked else {
            return;
        };

        match runner::parse_data(&path) {
            Ok(rows) => {
                if rows.is_empty() {
                    self.runner_data_error =
                        Some("that file has no rows to run".to_string());
                    self.runner_data.clear();
                    self.runner_data_path = Some(path.display().to_string());
                    return;
                }

                self.runner_iterations = rows.len() as u32;
                self.runner_data_error = None;
                self.runner_data = rows;
                self.runner_data_path = Some(path.display().to_string());
                self.notice = Some(format!(
                    "loaded {} data row(s) — one iteration each",
                    self.runner_data.len()
                ));
            }
            Err(err) => {
                self.runner_data_error = Some(err);
                self.runner_data.clear();
                self.runner_data_path = Some(path.display().to_string());
            }
        }
    }

    /// Starts the run configured in the modal.
    fn start_runner(&mut self) {
        let Some(index) = self.runner_collection else {
            return;
        };

        let Some(collection) = self.workspace.collections.get(index) else {
            return;
        };

        let requests = runner::flatten(&collection.requests);
        if requests.is_empty() {
            self.notice = Some("that collection has no requests to run".to_string());
            return;
        }

        let collection_name = if collection.name.trim().is_empty() {
            "Untitled collection".to_string()
        } else {
            collection.name.clone()
        };

        let config = runner::RunConfig {
            iterations: self.runner_iterations.max(1),
            delay_ms: self.runner_delay_ms,
            data: self.runner_data.clone(),
        };

        self.runner_rows.clear();
        self.runner_last = None;
        self.runner_running = true;
        self.runner_stop = Arc::new(AtomicBool::new(false));

        runner::spawn(
            &self.engine,
            collection_name,
            requests,
            self.vars(),
            config,
            self.runner_stop.clone(),
            self.runner_tx.clone(),
        );
    }

    fn stop_runner(&mut self) {
        self.runner_stop.store(true, Ordering::SeqCst);
        self.notice = Some("stopping the run…".to_string());
    }

    /// Applies runner progress from the background task.
    fn drain_runner(&mut self) {
        while let Ok(event) = self.runner_rx.try_recv() {
            match event {
                RunnerEvent::Row(row) => self.runner_rows.push(*row),
                RunnerEvent::Finished(run) | RunnerEvent::Stopped(run) => {
                    let run = *run;
                    self.runner_rows = run.rows.clone();
                    self.runner_running = false;
                    self.runner_last = Some(run.clone());
                    self.last_run = run.clone();

                    if let Err(err) = store::save_document(store::LAST_RUN_FILE, &run) {
                        self.notice = Some(format!("could not save the last run: {err}"));
                    } else {
                        self.notice = Some(format!(
                            "run {}: {} passed, {} failed",
                            if run.aborted { "stopped" } else { "finished" },
                            run.passed(),
                            run.failed()
                        ));
                    }
                }
                RunnerEvent::Failed(err) => {
                    self.runner_running = false;
                    self.notice = Some(err);
                }
            }
        }
    }

    /// Cancels every running monitor task and restarts the enabled ones.
    fn restart_monitors(&mut self) {
        if let Some(token) = self.monitor_token.take() {
            token.cancel();
        }

        let pairs: Vec<(Monitor, Collection)> = self
            .monitors
            .iter()
            .filter(|monitor| monitor.enabled)
            .filter_map(|monitor| {
                self.workspace
                    .collections
                    .iter()
                    .find(|collection| collection.id == monitor.collection_id)
                    .map(|collection| (monitor.clone(), collection.clone()))
            })
            .collect();

        if pairs.is_empty() {
            return;
        }

        let token = tokio_util::sync::CancellationToken::new();
        monitors::start_all(
            &self.engine,
            pairs,
            self.vars(),
            self.monitor_events_tx.clone(),
            token.clone(),
        );
        self.monitor_token = Some(token);
    }

    fn run_monitor_now(&mut self, index: usize) {
        let Some(monitor) = self.monitors.get(index).cloned() else {
            return;
        };

        let Some(collection) = self
            .workspace
            .collections
            .iter()
            .find(|collection| collection.id == monitor.collection_id)
            .cloned()
        else {
            self.notice = Some("that monitor's collection no longer exists".to_string());
            return;
        };

        monitors::run_now(
            &self.engine,
            monitor,
            collection,
            self.vars(),
            self.monitor_events_tx.clone(),
        );
        self.notice = Some("monitor run started".to_string());
    }

    fn drain_monitors(&mut self) {
        while let Ok(event) = self.monitor_events_rx.try_recv() {
            match event {
                MonitorEvent::Fired(run) => {
                    self.monitor_error = None;
                    self.monitor_results
                        .insert(run.monitor_id.clone(), run.run.clone());
                    self.notice = Some(format!(
                        "monitor `{}` ran: {} passed, {} failed",
                        run.name,
                        run.run.passed(),
                        run.run.failed()
                    ));
                }
                MonitorEvent::Failed { error, .. } => {
                    self.monitor_error = Some(error);
                }
            }
        }
    }

    fn sync_mock_routes(&self) {
        if let Ok(mut guard) = self.mock_routes_shared.lock() {
            *guard = self.mock_routes.clone();
        }
    }

    fn start_mock_server(&mut self) {
        self.sync_mock_routes();

        let token = tokio_util::sync::CancellationToken::new();
        match mocks::start(
            &self.engine.handle(),
            self.mock_port,
            self.mock_routes_shared.clone(),
            self.mock_log_tx.clone(),
            token.clone(),
        ) {
            Ok(port) => {
                self.mock_server = Some(token);
                self.mock_running_port = Some(port);
                self.mock_log.clear();
                self.notice = Some(format!("mock server listening on http://127.0.0.1:{port}"));
            }
            Err(err) => self.notice = Some(err),
        }
    }

    fn stop_mock_server(&mut self) {
        if let Some(token) = self.mock_server.take() {
            token.cancel();
        }
        self.mock_running_port = None;
        self.notice = Some("mock server stopped".to_string());
    }

    fn drain_mock_log(&mut self) {
        while let Ok(entry) = self.mock_log_rx.try_recv() {
            self.mock_log.push_back(entry);
            while self.mock_log.len() > mocks::MAX_LOG_ENTRIES {
                self.mock_log.pop_front();
            }
        }
    }

    fn runner_modal(&mut self, ctx: &egui::Context) {
        if !self.runner_open {
            return;
        }

        let mut open = true;
        let mut start = false;
        let mut stop = false;
        let mut pick_data = false;
        let mut remove_data = false;

        egui::Window::new("Collection runner")
            .open(&mut open)
            .resizable(true)
            .default_width(720.0)
            .default_height(440.0)
            .show(ctx, |ui| {
                let collection_name = self
                    .runner_collection
                    .and_then(|index| self.workspace.collections.get(index))
                    .map(|collection| collection.name.clone())
                    .unwrap_or_else(|| "—".to_string());

                ui.horizontal(|ui| {
                    ui.label("Collection");
                    ui.label(egui::RichText::new(collection_name).strong());
                });

                ui.horizontal(|ui| {
                    ui.label("Iterations");
                    ui.add_enabled(
                        !self.runner_running,
                        egui::DragValue::new(&mut self.runner_iterations).range(1..=1000),
                    );
                    ui.add_space(10.0);
                    ui.label("Delay");
                    ui.add_enabled(
                        !self.runner_running,
                        egui::DragValue::new(&mut self.runner_delay_ms)
                            .range(0..=60_000)
                            .suffix(" ms"),
                    );
                });

                ui.horizontal(|ui| {
                    ui.label("Data file");
                    if ui
                        .add_enabled(!self.runner_running, egui::Button::new("Choose\u{2026}"))
                        .on_hover_text("CSV with a header row, or a JSON array of objects")
                        .clicked()
                    {
                        pick_data = true;
                    }

                    if self.runner_data_path.is_some() {
                        if ui
                            .add_enabled(!self.runner_running, egui::Button::new("Remove"))
                            .clicked()
                        {
                            remove_data = true;
                        }
                    }

                    if self.runner_data.is_empty() {
                        ui.label(egui::RichText::new("none — one iteration per row").weak());
                    } else {
                        ui.label(format!("{} rows", self.runner_data.len()));
                    }
                });

                if let Some(path) = &self.runner_data_path {
                    ui.label(egui::RichText::new(path).monospace().weak());
                }
                if let Some(error) = &self.runner_data_error {
                    ui.label(
                        egui::RichText::new(error)
                            .color(egui::Color32::from_rgb(0xd9, 0x30, 0x25)),
                    );
                }

                ui.horizontal(|ui| {
                    if self.runner_running {
                        if ui.button("Stop").clicked() {
                            stop = true;
                        }
                        ui.spinner();
                    } else if ui.button("Start").clicked() {
                        start = true;
                    }
                });

                ui.separator();

                egui::ScrollArea::vertical()
                    .id_salt("runner_results")
                    .max_height(240.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.runner_rows.is_empty() {
                            ui.label(egui::RichText::new("No results yet.").weak());
                        }

                        egui::Grid::new("runner_table")
                            .num_columns(5)
                            .striped(true)
                            .show(ui, |ui| {
                                for heading in ["#", "Name", "Status", "Time", "Tests"] {
                                    ui.label(egui::RichText::new(heading).strong());
                                }
                                ui.end_row();

                                for row in &self.runner_rows {
                                    let color = if row.failed() {
                                        egui::Color32::from_rgb(0xd9, 0x30, 0x25)
                                    } else {
                                        egui::Color32::from_rgb(0x2e, 0xa0, 0x43)
                                    };

                                    ui.label(
                                        egui::RichText::new(row.iteration.to_string()).color(color),
                                    );
                                    ui.label(egui::RichText::new(&row.name).color(color));
                                    let status = row
                                        .status
                                        .map(|code| code.to_string())
                                        .unwrap_or_else(|| "err".to_string());
                                    ui.label(egui::RichText::new(status).color(color));
                                    ui.label(
                                        egui::RichText::new(format!("{} ms", row.elapsed_ms))
                                            .color(color),
                                    );
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{}/{}",
                                            row.tests_passed,
                                            row.tests_passed + row.tests_failed
                                        ))
                                        .color(color),
                                    );
                                    ui.end_row();
                                }
                            });
                    });

                ui.separator();

                let summary = self.runner_last.as_ref();
                match summary {
                    Some(run) => {
                        ui.label(format!(
                            "{} requests · {} passed · {} failed{}",
                            run.rows.len(),
                            run.passed(),
                            run.failed(),
                            if run.aborted { " · stopped early" } else { "" }
                        ));
                    }
                    None => {
                        let previous = &self.last_run;
                        if previous.rows.is_empty() {
                            ui.label(egui::RichText::new("No run yet.").weak());
                        } else {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Previous run of {}: {} passed, {} failed",
                                    previous.collection,
                                    previous.passed(),
                                    previous.failed()
                                ))
                                .weak(),
                            );
                        }
                    }
                }
            });

        if start {
            self.start_runner();
        }
        if stop {
            self.stop_runner();
        }
        if pick_data {
            self.pick_runner_data();
        }
        if remove_data {
            self.runner_data.clear();
            self.runner_data_path = None;
            self.runner_data_error = None;
        }
        if !open {
            self.runner_open = false;
        }
    }

    fn request_pane(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);

        if let Some((collection_index, request_index)) = self.selected {
            let mut renamed = false;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Name").weak());
                if let Some(request) = self
                    .workspace
                    .collections
                    .get_mut(collection_index)
                    .and_then(|collection| collection.requests.get_mut(request_index))
                {
                    renamed = ui
                        .add(
                            egui::TextEdit::singleline(&mut request.name)
                                .hint_text("unnamed — the sidebar shows its URL")
                                .desired_width(280.0),
                        )
                        .changed();
                }
            });
            if renamed {
                self.dirty = true;
            }
        }

        ui.horizontal(|ui| {
            for (tab, label) in [
                (RequestTab::Headers, "Headers"),
                (RequestTab::Body, "Body"),
                (RequestTab::Auth, "Auth"),
                (RequestTab::GraphQl, "GraphQL"),
                (RequestTab::Ws, "WS"),
            ] {
                if ui.selectable_label(self.tab == tab, label).clicked() {
                    self.tab = tab;
                    self.kind = match tab {
                        RequestTab::GraphQl => RequestKind::GraphQl,
                        RequestTab::Ws => RequestKind::WebSocket,
                        _ => RequestKind::Http,
                    };
                }
            }
            if self.selected.is_some() {
                ui.separator();
                if ui
                    .button("Save")
                    .on_hover_text("Write these edits back to the selected request")
                    .clicked()
                {
                    self.save_selected();
                }
            }
            if let Some(notice) = &self.notice {
                ui.label(egui::RichText::new(notice).weak());
            }
        });

        ui.horizontal(|ui| {
            ui.checkbox(&mut self.insecure, "Skip TLS verification")
                .on_hover_text("curl -k: accept self-signed certificates");
            ui.add_space(8.0);
            let mut has_timeout = self.timeout_secs.is_some();
            if ui.checkbox(&mut has_timeout, "Timeout").changed() {
                self.timeout_secs = if has_timeout { Some(30) } else { None };
            }
            if let Some(secs) = &mut self.timeout_secs {
                ui.add(
                    egui::DragValue::new(secs)
                        .range(1..=600)
                        .suffix(" s")
                        .speed(1.0),
                );
            }
        });
        ui.separator();

        match self.tab {
            RequestTab::Headers => {
                ui.label(egui::RichText::new("One per line: Key: Value").weak());
                let size = egui::vec2(ui.available_width(), ui.available_height().max(120.0));
                ui.add_sized(
                    size,
                    egui::TextEdit::multiline(&mut self.headers_text)
                        .code_editor()
                        .hint_text("Accept: application/json"),
                );
            }
            RequestTab::Body => {
                let size = egui::vec2(ui.available_width(), ui.available_height().max(120.0));
                ui.add_sized(
                    size,
                    egui::TextEdit::multiline(&mut self.body)
                        .code_editor()
                        .hint_text("{ \"hello\": \"world\" }"),
                );
            }
            RequestTab::Auth => self.auth_editor(ui),
            RequestTab::GraphQl => self.graphql_editor(ui),
            RequestTab::Ws => {
                ui.label(
                    egui::RichText::new(
                        "Put a ws:// or wss:// URL in the address bar, then press Connect. \
                         Ping frames are answered automatically.",
                    )
                    .weak(),
                );
            }
        }
    }

    /// Starts the configured OAuth 2.0 grant.
    fn start_oauth(&mut self) {
        let Auth::OAuth2 {
            client_id,
            client_secret,
            auth_url,
            token_url,
            scope,
            grant,
            ..
        } = self.auth.clone()
        else {
            return;
        };

        match grant {
            GrantType::ClientCredentials => {
                let http = self.engine.client(false);
                let tx = self.oauth_tx.clone();
                self.oauth_pending = true;
                self.engine.handle().spawn(async move {
                    let result =
                        oauth::client_credentials(&http, &client_id, &client_secret, &token_url, &scope)
                            .await;
                    let _ = tx.send(result);
                });
            }
            GrantType::AuthorizationCode => {
                match oauth::begin_authorization_code(
                    &client_id,
                    &client_secret,
                    &auth_url,
                    &token_url,
                    &scope,
                ) {
                    Ok(flow) => {
                        let copied = copy_to_clipboard(&flow.authorize_url);
                        self.oauth_flow = Some(flow);
                        self.notice = Some(match copied {
                            Ok(()) => "authorize URL copied — open it in a browser, then paste the code"
                                .to_string(),
                            Err(err) => format!("copy this URL manually ({err})"),
                        });
                    }
                    Err(err) => self.notice = Some(format!("OAuth 2.0: {err}")),
                }
            }
        }
    }

    /// Exchanges the pasted authorization code using the PKCE verifier.
    fn exchange_oauth_code(&mut self) {
        let Some(flow) = self.oauth_flow.clone() else {
            self.notice = Some("click Get token first to open the authorization URL".to_string());
            return;
        };

        let Auth::OAuth2 {
            client_id,
            client_secret,
            token_url,
            ..
        } = self.auth.clone()
        else {
            return;
        };

        let http = self.engine.client(false);
        let tx = self.oauth_tx.clone();
        let code = self.oauth_code.clone();
        self.oauth_pending = true;
        self.engine.handle().spawn(async move {
            let result = oauth::exchange_code(
                &http,
                &client_id,
                &client_secret,
                &token_url,
                &code,
                &flow.verifier,
            )
            .await;
            let _ = tx.send(result);
        });
    }

    /// Applies finished token requests.
    fn drain_oauth(&mut self) {
        while let Ok(result) = self.oauth_rx.try_recv() {
            self.oauth_pending = false;
            match result {
                Ok(token) => {
                    let var = match &self.auth {
                        Auth::OAuth2 { token_var, .. } => token_var.clone(),
                        _ => String::new(),
                    };
                    let var = if var.trim().is_empty() {
                        "access_token".to_string()
                    } else {
                        var.trim().to_string()
                    };

                    self.set_env_var(&var, &token.access_token);
                    if let Auth::OAuth2 { access_token, .. } = &mut self.auth {
                        *access_token = token.access_token.clone();
                    }

                    self.dirty = true;
                    self.notice = Some(format!("access token stored in {{{{{var}}}}}"));
                }
                Err(err) => self.notice = Some(format!("OAuth 2.0: {err}")),
            }
        }
    }

    /// Writes one environment variable, creating it when missing.
    fn set_env_var(&mut self, key: &str, value: &str) {
        match self
            .workspace
            .environment
            .vars
            .iter_mut()
            .find(|var| var.key == key)
        {
            Some(var) => {
                var.value = value.to_string();
                var.enabled = true;
            }
            None => self.workspace.environment.vars.push(EnvVar {
                key: key.to_string(),
                value: value.to_string(),
                enabled: true,
            }),
        }
        self.interpolated_vars = interp::vars_from(&self.workspace.environment);
    }

    fn auth_editor(&mut self, ui: &mut egui::Ui) {
        let mut kind = match self.auth {
            Auth::None => 0,
            Auth::Bearer { .. } => 1,
            Auth::Basic { .. } => 2,
            Auth::ApiKey { .. } => 3,
            Auth::OAuth2 { .. } => 4,
        };

        egui::ComboBox::from_id_salt("auth_kind")
            .selected_text(match kind {
                1 => "Bearer token",
                2 => "Basic auth",
                3 => "API key",
                4 => "OAuth 2.0",
                _ => "No auth",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut kind, 0, "No auth");
                ui.selectable_value(&mut kind, 1, "Bearer token");
                ui.selectable_value(&mut kind, 2, "Basic auth");
                ui.selectable_value(&mut kind, 3, "API key");
                ui.selectable_value(&mut kind, 4, "OAuth 2.0");
            });

        let mut get_token = false;
        let mut exchange = false;

        match kind {
            1 => {
                if !matches!(self.auth, Auth::Bearer { .. }) {
                    self.auth = Auth::Bearer {
                        token: String::new(),
                    };
                }
                if let Auth::Bearer { token } = &mut self.auth {
                    ui.add(
                        egui::TextEdit::singleline(token)
                            .hint_text("token")
                            .desired_width(f32::INFINITY),
                    );
                }
            }
            2 => {
                if !matches!(self.auth, Auth::Basic { .. }) {
                    self.auth = Auth::Basic {
                        username: String::new(),
                        password: String::new(),
                    };
                }
                if let Auth::Basic { username, password } = &mut self.auth {
                    ui.add(
                        egui::TextEdit::singleline(username)
                            .hint_text("username")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(password)
                            .hint_text("password")
                            .password(true)
                            .desired_width(f32::INFINITY),
                    );
                }
            }
            3 => {
                if !matches!(self.auth, Auth::ApiKey { .. }) {
                    self.auth = Auth::ApiKey {
                        key: String::new(),
                        value: String::new(),
                        location: ApiKeyLocation::Header,
                    };
                }
                if let Auth::ApiKey {
                    key,
                    value,
                    location,
                } = &mut self.auth
                {
                    ui.add(
                        egui::TextEdit::singleline(key)
                            .hint_text("X-Api-Key")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add(
                        egui::TextEdit::singleline(value)
                            .hint_text("value")
                            .desired_width(f32::INFINITY),
                    );
                    ui.horizontal(|ui| {
                        ui.selectable_value(location, ApiKeyLocation::Header, "In header");
                        ui.selectable_value(location, ApiKeyLocation::Query, "In query");
                    });
                }
            }
            4 => {
                if !matches!(self.auth, Auth::OAuth2 { .. }) {
                    self.auth = Auth::OAuth2 {
                        client_id: String::new(),
                        client_secret: String::new(),
                        auth_url: String::new(),
                        token_url: String::new(),
                        scope: String::new(),
                        grant: GrantType::AuthorizationCode,
                        access_token: String::new(),
                        token_var: "access_token".to_string(),
                    };
                }

                let Auth::OAuth2 {
                    client_id,
                    client_secret,
                    auth_url,
                    token_url,
                    scope,
                    grant,
                    access_token,
                    token_var,
                } = &mut self.auth
                else {
                    return;
                };

                egui::Grid::new("oauth_grid")
                    .num_columns(2)
                    .spacing([8.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Grant");
                        egui::ComboBox::from_id_salt("oauth_grant")
                            .selected_text(grant.label())
                            .show_ui(ui, |ui| {
                                for option in GrantType::ALL {
                                    ui.selectable_value(grant, option, option.label());
                                }
                            });
                        ui.end_row();

                        ui.label("client_id");
                        ui.add(
                            egui::TextEdit::singleline(client_id).desired_width(f32::INFINITY),
                        );
                        ui.end_row();

                        ui.label("client_secret");
                        ui.add(
                            egui::TextEdit::singleline(client_secret)
                                .password(true)
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();

                        ui.label("auth URL");
                        ui.add(
                            egui::TextEdit::singleline(auth_url)
                                .hint_text("https://provider/authorize")
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();

                        ui.label("token URL");
                        ui.add(
                            egui::TextEdit::singleline(token_url)
                                .hint_text("https://provider/token")
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();

                        ui.label("scope");
                        ui.add(
                            egui::TextEdit::singleline(scope)
                                .hint_text("read write")
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();

                        ui.label("store as");
                        ui.add(
                            egui::TextEdit::singleline(token_var)
                                .hint_text("access_token")
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();
                    });

                ui.horizontal(|ui| {
                    let label = match grant {
                        GrantType::ClientCredentials => "Get token",
                        GrantType::AuthorizationCode => "Get token (open browser)",
                    };
                    if ui
                        .add_enabled(!self.oauth_pending, egui::Button::new(label))
                        .clicked()
                    {
                        get_token = true;
                    }
                    if self.oauth_pending {
                        ui.spinner();
                    }
                    if !access_token.is_empty() {
                        ui.label(
                            egui::RichText::new("token ready")
                                .color(egui::Color32::from_rgb(0x2e, 0xa0, 0x43)),
                        );
                    }
                });

                if matches!(grant, GrantType::AuthorizationCode) {
                    if let Some(flow) = &self.oauth_flow {
                        ui.label(egui::RichText::new(&flow.authorize_url).monospace().weak());
                    }
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.oauth_code)
                                .hint_text("code from the redirect URL")
                                .desired_width((ui.available_width() - 110.0).max(120.0)),
                        );
                        if ui
                            .add_enabled(!self.oauth_pending, egui::Button::new("Exchange"))
                            .clicked()
                        {
                            exchange = true;
                        }
                    });
                }
            }
            _ => {
                self.auth = Auth::None;
            }
        }

        if get_token {
            self.start_oauth();
        }
        if exchange {
            self.exchange_oauth_code();
        }
    }

    fn tests_panel(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);

        if let Some(error) = &self.script_error {
            ui.label(
                egui::RichText::new(error)
                    .color(egui::Color32::from_rgb(0xd9, 0x30, 0x25))
                    .monospace(),
            );
        }

        let passed = self.test_results.iter().filter(|test| test.passed).count();
        let failed = self.test_results.len() - passed;
        ui.label(
            egui::RichText::new(format!("Tests: {passed} passed, {failed} failed")).weak(),
        );

        egui::ScrollArea::vertical()
            .id_salt("script_tests_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for test in &self.test_results {
                    let (mark, color) = if test.passed {
                        ("\u{2713}", egui::Color32::from_rgb(0x2e, 0xa0, 0x43))
                    } else {
                        ("\u{2717}", egui::Color32::from_rgb(0xd9, 0x30, 0x25))
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(format!("{mark} {}", test.name)).color(color));
                        if let Some(message) = &test.message {
                            ui.label(egui::RichText::new(message).weak());
                        }
                    });
                }
            });
    }

    fn graphql_editor(&mut self, ui: &mut egui::Ui) {
        let mut introspect = false;

        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("POST · application/json (locked while this tab is open)")
                    .weak(),
            );
            if ui
                .add_enabled(
                    !self.introspection_pending && !self.url.trim().is_empty(),
                    egui::Button::new("Introspect"),
                )
                .clicked()
            {
                introspect = true;
            }
            if self.introspection_pending {
                ui.spinner();
            }
        });

        ui.add_space(4.0);
        ui.label(egui::RichText::new("Query").weak());
        let mut query_layouter = |ui: &egui::Ui, text: &str, wrap: f32| {
            let job = highlight::editor_layout_job(ui, text, "GraphQL", &["graphql"], wrap);
            ui.fonts(|fonts| fonts.layout_job(job))
        };
        ui.add(
            egui::TextEdit::multiline(&mut self.graphql_query)
                .code_editor()
                .desired_rows(10)
                .desired_width(f32::INFINITY)
                .layouter(&mut query_layouter)
                .hint_text("query Viewer { viewer { login } }"),
        );

        ui.add_space(4.0);
        ui.label(egui::RichText::new("Variables (JSON)").weak());
        let mut variables_layouter = |ui: &egui::Ui, text: &str, wrap: f32| {
            let job = highlight::editor_layout_job(ui, text, "JSON", &["json"], wrap);
            ui.fonts(|fonts| fonts.layout_job(job))
        };
        ui.add(
            egui::TextEdit::multiline(&mut self.graphql_variables)
                .code_editor()
                .desired_rows(5)
                .desired_width(f32::INFINITY)
                .layouter(&mut variables_layouter)
                .hint_text("{ \"id\": 1 }"),
        );

        if let Some(result) = &self.introspection {
            ui.add_space(6.0);
            egui::CollapsingHeader::new("Introspection result")
                .default_open(true)
                .show(ui, |ui| {
                    match result {
                        Ok(body) => {
                            let job = highlight::layout_job_for(ui, body, "JSON", &["json"]);
                            ui.add(egui::Label::new(job));
                        }
                        Err(err) => {
                            ui.label(
                                egui::RichText::new(err)
                                    .color(egui::Color32::from_rgb(0xd9, 0x30, 0x25)),
                            );
                        }
                    }
                });
        }

        if introspect {
            self.introspect_graphql();
        }
    }

    /// Sends the introspection query to the current URL.
    fn introspect_graphql(&mut self) {
        let vars = self.vars();
        let url = interp::interpolate(self.url.trim(), &vars);
        if url.is_empty() {
            self.notice = Some("set a URL before introspecting".to_string());
            return;
        }

        let mut headers = parse_header_lines(&self.headers_text)
            .into_iter()
            .map(|(key, value)| {
                (
                    interp::interpolate(&key, &vars),
                    interp::interpolate(&value, &vars),
                )
            })
            .collect::<Vec<_>>();
        graphql::ensure_content_type(&mut headers);

        let body = graphql::body(graphql::INTROSPECTION_QUERY, "").unwrap_or_default();
        let job = Job {
            method: Method::Post,
            url,
            headers,
            body: Some(body),
            auth: interp::auth(&self.auth, &vars),
            timeout_secs: self.timeout_secs,
            insecure: self.insecure,
            proxy_url: None,
        };

        let client = self.engine.client(self.insecure);
        let tx = self.introspection_tx.clone();
        self.introspection_pending = true;
        self.introspection = None;

        self.engine.handle().spawn(async move {
            let started = std::time::Instant::now();
            let result = execute(&client, &job, started)
                .await
                .map(|data| data.body);
            let _ = tx.send(result);
        });
    }

    fn drain_introspection(&mut self) {
        while let Ok(result) = self.introspection_rx.try_recv() {
            self.introspection_pending = false;
                self.introspection = Some(match result {
                Ok(body) => Ok(pretty_body(&body, None)),
                Err(err) => Err(err),
            });
        }
    }

    fn ws_connect(&mut self) {
        match ws::connect(
            &self.engine.handle(),
            self.url.trim().to_string(),
            self.ws_tx.clone(),
        ) {
            Ok(commands) => {
                self.ws_commands = Some(commands);
                self.ws_status = WsStatus::Connecting;
                self.ws_log.clear();
                self.error = None;
            }
            Err(err) => {
                self.ws_status = WsStatus::Disconnected;
                self.error = Some(err);
            }
        }
    }

    fn ws_disconnect(&mut self) {
        if let Some(commands) = &self.ws_commands {
            let _ = commands.send(WsCommand::Close);
        }
        self.ws_commands = None;
        self.ws_status = WsStatus::Disconnected;
    }

    fn ws_send(&mut self) {
        let text = self.ws_input.trim().to_string();
        if text.is_empty() {
            return;
        }

        let Some(commands) = &self.ws_commands else {
            return;
        };

        if commands.send(WsCommand::Text(text.clone())).is_ok() {
            ws::push_log(
                &mut self.ws_log,
                LogLine {
                    text,
                    outgoing: true,
                },
            );
            self.ws_input.clear();
        }
    }

    fn drain_ws(&mut self) {
        while let Ok(event) = self.ws_rx.try_recv() {
            match event {
                WsEvent::Connected => self.ws_status = WsStatus::Connected,
                WsEvent::Message { text, outgoing } => {
                    ws::push_log(&mut self.ws_log, LogLine { text, outgoing })
                }
                WsEvent::Closed(reason) => {
                    self.ws_status = WsStatus::Disconnected;
                    self.ws_commands = None;
                    if !reason.is_empty() {
                        ws::push_log(
                            &mut self.ws_log,
                            LogLine {
                                text: format!("closed: {reason}"),
                                outgoing: false,
                            },
                        );
                    }
                }
                WsEvent::Error(err) => {
                    self.ws_status = WsStatus::Disconnected;
                    self.ws_commands = None;
                    self.error = Some(err);
                }
            }
        }
    }

    fn ws_panel(&mut self, ui: &mut egui::Ui) {
        let mut disconnect = false;
        let mut send = false;

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let (color, label) = match self.ws_status {
                WsStatus::Connected => (egui::Color32::from_rgb(0x2e, 0xa0, 0x43), "connected"),
                WsStatus::Connecting => (egui::Color32::from_rgb(0xd9, 0x8a, 0x00), "connecting"),
                WsStatus::Disconnected => (egui::Color32::from_rgb(0xd9, 0x30, 0x25), "disconnected"),
            };
            ui.label(egui::RichText::new("\u{25cf}").color(color));
            ui.label(egui::RichText::new(label).color(color));
            ui.label(
                egui::RichText::new(format!("· {} messages", self.ws_log.len())).weak(),
            );
            if self.ws_status == WsStatus::Connected
                && ui.button("Disconnect").clicked()
            {
                disconnect = true;
            }
        });

        let log_height = (ui.available_height() - 36.0).max(60.0);
        egui::ScrollArea::vertical()
            .id_salt("ws_log")
            .stick_to_bottom(true)
            .max_height(log_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.ws_log.is_empty() {
                    ui.label(egui::RichText::new("No messages yet.").weak());
                }
                for line in &self.ws_log {
                    let (prefix, color) = if line.outgoing {
                        (
                            "\u{2192}",
                            egui::Color32::from_rgb(0x1a, 0x73, 0xe8),
                        )
                    } else {
                        ("\u{2190}", ui.visuals().text_color())
                    };
                    ui.label(
                        egui::RichText::new(format!("{prefix} {}", line.text))
                            .monospace()
                            .color(color),
                    );
                }
            });

        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.ws_input)
                    .hint_text("message to send")
                    .desired_width((ui.available_width() - 80.0).max(120.0)),
            );
            let submitted =
                edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));

            let connected = self.ws_status == WsStatus::Connected;
            if ui
                .add_enabled(connected, egui::Button::new("Send"))
                .clicked()
                || (submitted && connected)
            {
                send = true;
            }
        });

        if send {
            self.ws_send();
        }
        if disconnect {
            self.ws_disconnect();
        }
    }

    fn response_pane(&mut self, ui: &mut egui::Ui) {
        let mut export = false;
        ui.horizontal(|ui| {
            if ui
                .button("Export as cURL")
                .on_hover_text("Copy this request as a curl command")
                .clicked()
            {
                export = true;
            }
        });
        if export {
            self.export_curl();
        }

        if self.kind == RequestKind::WebSocket {
            self.ws_panel(ui);
            return;
        }

        if let Some(error) = &self.error {
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(error)
                    .color(egui::Color32::from_rgb(0xd9, 0x30, 0x25))
                    .monospace(),
            );
            return;
        }

        let Some(response) = &self.response else {
            ui.add_space(16.0);
            ui.label(egui::RichText::new("No response yet — press Send.").weak());
            return;
        };

        let content_type = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str());
        let body = pretty_body(&response.body, content_type);
        let status = response.status;
        let status_text = response.status_text.clone();
        let elapsed_ms = response.elapsed.as_millis();
        let raw_len = response.body.len();
        let resp_headers = response.headers.clone();

        let mut copy_body = false;
        let mut export_curl = false;
        let mut open_webview = false;
        let is_html = content_type
            .map(|value| value.to_ascii_lowercase().contains("html"))
            .unwrap_or(false)
            || body.trim_start().starts_with('<');

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{status} {status_text}"))
                    .color(status_color(status))
                    .strong(),
            );
            ui.label(
                egui::RichText::new(format!("· {elapsed_ms} ms · {raw_len} bytes")).weak(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Export as cURL").clicked() {
                    export_curl = true;
                }
                if ui.button("Copy").clicked() {
                    copy_body = true;
                }
                if is_html && ui.button("Open in WebView").clicked() {
                    open_webview = true;
                }
            });
        });

        ui.add_space(2.0);
        egui::CollapsingHeader::new(format!("Headers ({})", resp_headers.len()))
            .default_open(false)
            .show(ui, |ui| {
                for (name, value) in &resp_headers {
                    ui.label(egui::RichText::new(format!("{name}: {value}")).monospace());
                }
            });

        let is_json = content_type
            .map(|value| value.to_ascii_lowercase().contains("json"))
            .unwrap_or(false)
            || body.trim_start().starts_with('{')
            || body.trim_start().starts_with('[');

        egui::ScrollArea::vertical()
            .id_salt("response_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if is_json {
                    let job = highlight::json_layout_job(ui, &body);
                    ui.add(egui::Label::new(job));
                } else {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&body).monospace())
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                }
            });

        if copy_body {
            match copy_to_clipboard(&body) {
                Ok(()) => self.notice = Some("Copied response body".to_string()),
                Err(err) => self.error = Some(err),
            }
        }
        if export_curl {
            let body_opt = if self.body.trim().is_empty() {
                None
            } else {
                Some(self.body.as_str())
            };
            let cmd = curl::format(
                self.method,
                &self.url,
                &parse_header_lines(&self.headers_text),
                body_opt,
                &self.auth,
                self.timeout_secs,
                self.insecure,
            );
            match copy_to_clipboard(&cmd) {
                Ok(()) => self.notice = Some("Copied cURL command".to_string()),
                Err(err) => self.error = Some(err),
            }
        }
        if open_webview {
            match write_private_preview_html(&body) {
                Ok(preview_path) => {
                    let target = preview_path.to_string_lossy().into_owned();
                    let cfg = self.workspace.settings.webview.clone();
                    self.open_in_webview(&cfg, &target);
                }
                Err(err) => self.error = Some(format!("preview write error: {err}")),
            }
        }
    }

    fn open_in_webview(&mut self, cfg: &tongs::model::WebViewConfig, target: &str) {
        let safe_target = match validate_webview_target(target) {
            Ok(valid) => valid,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };
        match cfg.mode {
            WebViewMode::Disabled => {
                self.notice = Some("BYO WebView is disabled in settings".to_string());
            }
            WebViewMode::SystemBrowser => {
                let res = if cfg!(windows) {
                    std::process::Command::new("rundll32")
                        .args(["url.dll,FileProtocolHandler", &safe_target])
                        .spawn()
                } else if cfg!(target_os = "macos") {
                    std::process::Command::new("open")
                        .args(["--", &safe_target])
                        .spawn()
                } else {
                    std::process::Command::new("xdg-open")
                        .args(["--", &safe_target])
                        .spawn()
                };
                match res {
                    Ok(_) => self.notice = Some("Opened in system browser".to_string()),
                    Err(err) => self.error = Some(format!("failed to open browser: {err}")),
                }
            }
            WebViewMode::CustomExecutable => {
                let exe = cfg.executable_path.trim();
                if exe.is_empty() {
                    self.error = Some("set WebView executable path in BYO settings".to_string());
                    return;
                }
                let args: Vec<String> = if cfg.extra_args.trim().is_empty() {
                    vec!["--".to_string(), safe_target.clone()]
                } else {
                    let mut replaced = false;
                    let mut out: Vec<String> = cfg
                        .extra_args
                        .split_whitespace()
                        .map(|part| {
                            if part.contains("{url}") {
                                replaced = true;
                                part.replace("{url}", &safe_target)
                            } else {
                                part.to_string()
                            }
                        })
                        .collect();
                    if !replaced {
                        out.push("--".to_string());
                        out.push(safe_target);
                    }
                    out
                };
                match std::process::Command::new(exe).args(&args).spawn() {
                    Ok(_) => self.notice = Some(format!("Opened in {exe}")),
                    Err(err) => self.error = Some(format!("failed to launch {exe}: {err}")),
                }
            }
        }
    }

    fn cloud_push(&mut self, workspace: &Workspace) {
        #[derive(serde::Serialize)]
        struct SyncPayload<'a> {
            collections: &'a [Collection],
            environment: &'a tongs::model::Environment,
        }
        let url = workspace.settings.cloud.endpoint_url.trim().to_string();
        let token = workspace.settings.cloud.auth_token.trim().to_string();
        let Ok(body) = serde_json::to_string_pretty(&SyncPayload {
            collections: &workspace.collections,
            environment: &workspace.environment,
        }) else {
            self.error = Some("failed to serialize workspace for cloud sync".to_string());
            return;
        };

        let result = sync_request(Method::Put, &url, &token, Some(body));
        match result {
            Ok((status, _)) if (200..300).contains(&status) => {
                self.error = None;
                self.notice = Some(format!("Pushed workspace to BYO cloud ({status})"));
            }
            Ok((status, text)) => {
                self.error = Some(format!("cloud push failed ({status}): {text}"));
            }
            Err(err) => self.error = Some(format!("cloud push error: {err}")),
        }
    }

    fn cloud_pull(&mut self, workspace: &mut Workspace) {
        #[derive(serde::Deserialize)]
        struct SyncPayload {
            #[serde(default)]
            collections: Vec<Collection>,
            #[serde(default)]
            environment: Option<tongs::model::Environment>,
        }
        let url = workspace.settings.cloud.endpoint_url.trim().to_string();
        let token = workspace.settings.cloud.auth_token.trim().to_string();
        match sync_request(Method::Get, &url, &token, None) {
            Ok((status, text)) if (200..300).contains(&status) => {
                match serde_json::from_str::<SyncPayload>(&text) {
                    Ok(payload) => {
                        workspace.collections = payload.collections;
                        if let Some(env) = payload.environment {
                            workspace.environment = env;
                        }
                        self.selected = None;
                        self.error = None;
                        self.notice = Some(format!(
                            "Pulled {} collection(s) from BYO cloud",
                            workspace.collections.len()
                        ));
                    }
                    Err(err) => {
                        self.error = Some(format!("invalid cloud workspace JSON: {err}"));
                    }
                }
            }
            Ok((status, text)) => {
                self.error = Some(format!("cloud pull failed ({status}): {text}"));
            }
            Err(err) => self.error = Some(format!("cloud pull error: {err}")),
        }
    }
}

impl eframe::App for Tongs {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ui(ctx);
    }
}

impl Tongs {
    /// Draws one frame. Split out of [`eframe::App::update`] so the whole
    /// layout can be exercised headlessly in tests.
    fn ui(&mut self, ctx: &egui::Context) {
        self.drain_replies();
        self.drain_oauth();
        self.drain_runner();
        self.drain_introspection();
        self.drain_ws();
        self.drain_mock_log();
        self.drain_monitors();
        self.interpolated_vars = interp::vars_from(&self.workspace.environment);
        if self.in_flight
            || self.runner_running
            || self.oauth_pending
            || self.introspection_pending
            || self.ws_status == WsStatus::Connecting
            || self.mock_server.is_some()
            || self.monitors.iter().any(|monitor| monitor.enabled)
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        self.top_bar(ctx);
        self.curl_modal(ctx);
        self.runner_modal(ctx);

        egui::TopBottomPanel::bottom("post_script_panel")
            .resizable(true)
            .default_height(96.0)
            .min_height(28.0)
            .show(ctx, |ui| {
                egui::CollapsingHeader::new(egui::RichText::new("Post-response script").weak())
                    .id_salt("post_script_header")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.post_script)
                                .code_editor()
                                .desired_rows(4)
                                .desired_width(f32::INFINITY)
                                .hint_text(
                                    "pm.test('ok', function () { pm.expect(pm.response.code).to.equal(200); });",
                                ),
                        );
                        ui.label(
                            egui::RichText::new(
                                "pm.response code/headers/json()/text() · pm.test · pm.expect",
                            )
                            .weak()
                            .small(),
                        );
                    });
            });

        if !self.test_results.is_empty() || self.script_error.is_some() {
            egui::TopBottomPanel::bottom("script_tests_panel")
                .resizable(true)
                .default_height(84.0)
                .min_height(24.0)
                .show(ctx, |ui| self.tests_panel(ui));
        }

        // The response panel is added before the sidebar so it spans the whole
        // window width; panels only occupy what earlier panels leave behind.
        egui::TopBottomPanel::bottom("response_panel")
            .resizable(true)
            .default_height(300.0)
            .min_height(140.0)
            .show(ctx, |ui| self.response_pane(ui));

        self.sidebar(ctx);

        egui::CentralPanel::default().show(ctx, |ui| self.request_pane(ui));

        if self.dirty {
            self.dirty = false;
            self.persist();
        }
    }
}

/// Maximum size (20 MiB) accepted for Postman/OpenAPI import files.
const MAX_IMPORT_BYTES: u64 = 20 * 1024 * 1024;

fn read_bounded_file(path: &std::path::Path, max_bytes: u64) -> Result<String, String> {
    use std::io::Read;

    let meta = std::fs::metadata(path).map_err(|err| err.to_string())?;
    if !meta.is_file() {
        return Err("import path is not a regular file".to_string());
    }
    if meta.len() > max_bytes {
        return Err(format!("file exceeds {} MiB import limit", max_bytes / (1024 * 1024)));
    }
    let file = std::fs::File::open(path).map_err(|err| err.to_string())?;
    let mut buf = String::new();
    file.take(max_bytes + 1)
        .read_to_string(&mut buf)
        .map_err(|err| err.to_string())?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("file exceeds {} MiB import limit", max_bytes / (1024 * 1024)));
    }
    Ok(buf)
}

fn preview_dir() -> std::path::PathBuf {
    store::dir().join("previews")
}

fn write_private_preview_html(body: &str) -> Result<std::path::PathBuf, String> {
    use std::io::Write;

    let dir = preview_dir();
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }

    let path = dir.join(format!("preview-{}.html", new_id("html")));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path).map_err(|err| err.to_string())?;
    file.write_all(body.as_bytes()).map_err(|err| err.to_string())?;
    Ok(path)
}

fn validate_webview_target(target: &str) -> Result<String, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("no URL or file to open in WebView".to_string());
    }
    if trimmed.starts_with('-') || trimmed.chars().any(|c| c.is_control()) {
        return Err("refusing unsafe WebView target".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    let candidate = std::path::Path::new(trimmed);
    let base = std::fs::canonicalize(preview_dir()).map_err(|_| {
        "WebView only allows http://, https://, or generated preview HTML files".to_string()
    })?;
    let canon = std::fs::canonicalize(candidate).map_err(|_| {
        "WebView only allows http://, https://, or generated preview HTML files".to_string()
    })?;
    let is_html = canon
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html"));
    if canon.starts_with(&base) && is_html {
        return Ok(canon.to_string_lossy().into_owned());
    }
    Err("WebView only allows http://, https://, or generated preview HTML files".to_string())
}

/// Headless smoke test: performs one GET through the real engine and prints the
/// result. Used to verify the network stack without a display.
fn selftest() -> i32 {
    let (reply_tx, reply_rx) = channel::<Reply>();
    let engine = match spawn_engine(reply_tx) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("selftest: {err}");
            return 1;
        }
    };

    let job = Job {
        method: Method::Get,
        url: "https://httpbin.org/get".to_string(),
        ..Job::default()
    };

    if let Err(err) = engine.submit(job) {
        eprintln!("selftest: {err}");
        return 1;
    }

    match reply_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(Reply { result: Ok(data) }) => {
            println!(
                "selftest ok: status={} elapsed={}ms bytes={}",
                data.status,
                data.elapsed.as_millis(),
                data.body.len()
            );
            let preview: String = pretty_body(&data.body, None).chars().take(400).collect();
            println!("{preview}");
            0
        }
        Ok(Reply { result: Err(err) }) => {
            eprintln!("selftest failed: {err}");
            1
        }
        Err(err) => {
            eprintln!("selftest timed out: {err}");
            1
        }
    }
}

fn main() -> eframe::Result<()> {
    if std::env::args().skip(1).any(|arg| arg == "--selftest") {
        std::process::exit(selftest());
    }

    let (reply_tx, reply_rx) = channel::<Reply>();
    let engine = match spawn_engine(reply_tx) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("tongs: {err}");
            std::process::exit(1);
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([860.0, 520.0])
            .with_title("Tongs"),
        ..Default::default()
    };

    eframe::run_native(
        "Tongs",
        options,
        Box::new(move |_cc| Ok(Box::new(Tongs::new(engine, reply_rx)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bounding box of everything one frame painted, at the given size.
    fn frame_extent(app: &mut Tongs, ctx: &egui::Context, size: egui::Vec2) -> egui::Rect {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| app.ui(ctx));

        let mut rect = egui::Rect::NOTHING;
        for clipped in &output.shapes {
            let bounds = clipped
                .shape
                .visual_bounding_rect()
                .intersect(clipped.clip_rect);
            if bounds.is_positive() {
                rect = rect.union(bounds);
            }
        }
        rect
    }

    fn headless_app() -> Tongs {
        let (reply_tx, reply_rx) = channel::<Reply>();
        let engine = spawn_engine(reply_tx).expect("the engine should start");
        Tongs::new(engine, reply_rx)
    }

    #[test]
    fn the_layout_stays_inside_the_window_and_does_not_drift() {
        let ctx = egui::Context::default();
        let mut app = headless_app();
        let size = egui::vec2(1280.0, 800.0);

        let extents: Vec<egui::Rect> = (0..12)
            .map(|_| frame_extent(&mut app, &ctx, size))
            .collect();

        for (index, rect) in extents.iter().enumerate() {
            assert!(
                rect.max.x <= size.x + 1.0,
                "frame {index} painted to x={} (window is {} wide)",
                rect.max.x,
                size.x
            );
            assert!(
                rect.max.y <= size.y + 1.0,
                "frame {index} painted to y={} (window is {} tall)",
                rect.max.y,
                size.y
            );
        }

        let warm = extents[6];
        let last = extents[11];
        assert!(
            (warm.width() - last.width()).abs() < 1.0,
            "layout width drifted from {} to {} over six frames",
            warm.width(),
            last.width()
        );
        assert!(
            (warm.height() - last.height()).abs() < 1.0,
            "layout height drifted from {} to {} over six frames",
            warm.height(),
            last.height()
        );
    }

    #[test]
    fn the_layout_also_holds_in_a_narrow_window() {
        let ctx = egui::Context::default();
        let mut app = headless_app();
        let size = egui::vec2(640.0, 480.0);

        let first = frame_extent(&mut app, &ctx, size);
        let mut last = first;
        for _ in 0..8 {
            last = frame_extent(&mut app, &ctx, size);
        }

        assert!(
            last.max.x <= size.x + 1.0,
            "narrow layout painted to x={} (window is {} wide)",
            last.max.x,
            size.x
        );
    }

    /// A window full of the widest content the app can produce.
    fn load_wide_content(app: &mut Tongs) {
        app.url = format!("https://example.test/{}", "segment/".repeat(40));
        app.headers_text = (0..30)
            .map(|index| format!("X-Header-{index}: {}", "v".repeat(120)))
            .collect::<Vec<_>>()
            .join("\n");
        app.body = format!("{{\"key\":\"{}\"}}", "x".repeat(4000));
        app.tab = RequestTab::GraphQl;
        app.kind = RequestKind::GraphQl;
        app.graphql_query = format!("query {{ {} }}", "field ".repeat(400));
        app.graphql_variables = format!("{{\"a\":\"{}\"}}", "y".repeat(2000));
        app.response = Some(ResponseData {
            status: 200,
            status_text: "OK".to_string(),
            headers: vec![(
                "content-type".to_string(),
                "application/json".to_string(),
            )],
            body: format!("{{\"a\":\"{}\"}}", "z".repeat(5000)),
            elapsed: Duration::from_millis(12),
        });
        app.test_results = (0..10)
            .map(|index| TestResult {
                name: format!("test number {index} with a fairly long name"),
                passed: index % 2 == 0,
                message: Some("expected 1 to equal 2".to_string()),
            })
            .collect();
        app.curl_open = true;
        app.curl_text = format!("curl {}https://a.test", "-H 'X-Pad: y' ".repeat(40));
    }

    #[test]
    fn wide_content_settles_instead_of_creeping() {
        let ctx = egui::Context::default();
        let mut app = headless_app();
        load_wide_content(&mut app);

        let size = egui::vec2(1280.0, 800.0);
        let extents: Vec<egui::Rect> = (0..16)
            .map(|_| frame_extent(&mut app, &ctx, size))
            .collect();

        let warm = extents[8];
        let last = extents[15];
        assert!(
            (warm.width() - last.width()).abs() < 1.0,
            "content width crept from {} to {} over seven frames",
            warm.width(),
            last.width()
        );
        assert!(
            (warm.height() - last.height()).abs() < 1.0,
            "content height crept from {} to {} over seven frames",
            warm.height(),
            last.height()
        );
        assert!(
            (warm.min.x - last.min.x).abs() < 1.0,
            "content drifted horizontally from x={} to x={}",
            warm.min.x,
            last.min.x
        );
    }

    #[test]
    fn deleting_a_collection_keeps_the_selection_aligned() {
        assert_eq!(
            selection_after_collection_removed(Some((2, 0)), 0),
            Some((1, 0))
        );
        assert_eq!(selection_after_collection_removed(Some((1, 3)), 1), None);
        assert_eq!(
            selection_after_collection_removed(Some((0, 0)), 2),
            Some((0, 0))
        );
        assert_eq!(selection_after_collection_removed(None, 0), None);
    }

    #[test]
    fn deleting_a_request_shifts_or_clears_the_selection() {
        assert_eq!(
            selection_after_request_removed(Some((1, 2)), 1, 0),
            Some((1, 1))
        );
        assert_eq!(selection_after_request_removed(Some((1, 0)), 1, 0), None);
        assert_eq!(
            selection_after_request_removed(Some((0, 2)), 1, 0),
            Some((0, 2))
        );
        assert_eq!(
            selection_after_request_removed(Some((1, 1)), 1, 3),
            Some((1, 1))
        );
    }

    #[test]
    fn selecting_a_request_loads_every_editor_field() {
        let request = SavedRequest {
            id: "req-1".to_string(),
            name: "Get IP".to_string(),
            method: Method::Post,
            url: "https://httpbin.org/post".to_string(),
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: "{\"a\":1}".to_string(),
            auth: Auth::Bearer {
                token: "tok".to_string(),
            },
            timeout_secs: Some(12),
            insecure: true,
            kind: RequestKind::GraphQl,
            graphql_query: "query { a }".to_string(),
            ..SavedRequest::default()
        };

        let loaded = load_request(&request);
        assert_eq!(loaded.method, Method::Post);
        assert_eq!(loaded.url, "https://httpbin.org/post");
        assert_eq!(loaded.headers_text, "Content-Type: application/json");
        assert_eq!(loaded.body, "{\"a\":1}");
        assert!(matches!(loaded.auth, Auth::Bearer { ref token } if token == "tok"));
        assert_eq!(loaded.timeout_secs, Some(12));
        assert!(loaded.insecure);
        assert_eq!(loaded.kind, RequestKind::GraphQl);
        assert_eq!(loaded.graphql_query, "query { a }");
        assert!(loaded.graphql_variables.is_empty());
        assert!(loaded.pre_request_script.is_empty());
    }

    #[test]
    fn webview_target_allows_http_https_and_rejects_flags_or_other_schemes() {
        assert!(validate_webview_target("https://httpbin.org/get").is_ok());
        assert!(validate_webview_target("http://127.0.0.1:4010/test").is_ok());
        assert!(validate_webview_target("").is_err());
        assert!(validate_webview_target("--gpu-launcher=calc").is_err());
        assert!(validate_webview_target("file:///etc/passwd").is_err());
        assert!(validate_webview_target("ms-msdt:/id").is_err());
        assert!(validate_webview_target("https://example.com/\ncalc").is_err());
    }
}
