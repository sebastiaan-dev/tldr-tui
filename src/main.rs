use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Stdout},
    path::PathBuf,
    process::Command,
    sync::{LazyLock, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use chrono::{Datelike, Days, Local, NaiveDate};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use duckdb::{params, Connection, OptionalExt};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Frame, Terminal,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use syntect::{
    easy::HighlightLines,
    highlighting::{Style as SyntectStyle, Theme, ThemeSet},
    parsing::SyntaxSet,
};

const DEFAULT_REPO: &str = "duckdb/duckdb";
const MAX_DIFF_LINES: usize = 2_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    repositories: Vec<String>,
    #[serde(default = "default_ignored_file_patterns")]
    ignored_file_patterns: Vec<String>,
    #[serde(default)]
    llm: LlmConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            repositories: vec![DEFAULT_REPO.to_string()],
            ignored_file_patterns: default_ignored_file_patterns(),
            llm: LlmConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmConfig {
    #[serde(default = "default_llm_provider")]
    provider: String,
    #[serde(default = "default_llm_endpoint")]
    endpoint: String,
    #[serde(default = "default_llm_model")]
    model: String,
    #[serde(default = "default_llm_api_key_env")]
    api_key_env: String,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: default_llm_provider(),
            endpoint: default_llm_endpoint(),
            model: default_llm_model(),
            api_key_env: default_llm_api_key_env(),
        }
    }
}

fn default_llm_provider() -> String {
    "openai-compatible".to_string()
}

fn default_llm_endpoint() -> String {
    "https://opencode.ai/zen/go/v1/chat/completions".to_string()
}

fn default_llm_model() -> String {
    "deepseek-v4-pro".to_string()
}

fn default_llm_api_key_env() -> String {
    "OPENCODE_GO_API_KEY".to_string()
}

fn default_ignored_file_patterns() -> Vec<String> {
    vec![
        "*.test".to_string(),
        "*.test.*".to_string(),
        "test/**".to_string(),
        "**/test/**".to_string(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Report {
    repo: String,
    date: NaiveDate,
    generated_at: String,
    pull_requests: Vec<PullRequest>,
    markdown: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PullRequest {
    number: u64,
    title: String,
    url: String,
    author: String,
    closed_at: String,
    labels: Vec<String>,
    body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChangedFile {
    path: String,
    additions: i64,
    deletions: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PrExtras {
    #[serde(default)]
    files: Option<Vec<ChangedFile>>,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    discussion: Option<PrDiscussion>,
    #[serde(default)]
    linked_issue: Option<Option<IssueDetails>>,
    #[serde(default)]
    llm_report: Option<LlmPrReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrDiscussion {
    comments: Vec<Comment>,
    reviews: Vec<Review>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Comment {
    author: String,
    body: String,
    created_at: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Review {
    author: String,
    body: String,
    submitted_at: Option<String>,
    state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LinkedIssue {
    repo: String,
    number: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IssueDetails {
    repo: String,
    number: u64,
    title: String,
    body: String,
    author: String,
    state: String,
    url: String,
    labels: Vec<String>,
    created_at: Option<String>,
    closed_at: Option<String>,
    comments: Vec<Comment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmPrReport {
    headline: String,
    one_sentence_summary: String,
    subsystems: Vec<String>,
    change_kind: String,
    user_visible: LlmUserVisible,
    database_context: Vec<LlmContextItem>,
    impact: LlmImpact,
    downstream_effects: Vec<String>,
    review_focus: Vec<String>,
    notable_files: Vec<LlmNotableFile>,
    confidence: String,
    missing_evidence: Vec<String>,
    generated_at: String,
    model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmUserVisible {
    classification: String,
    explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmContextItem {
    concept: String,
    explanation: String,
    relation_to_pr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmImpact {
    correctness: String,
    performance: String,
    compatibility: String,
    maintainability: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmNotableFile {
    path: String,
    why_it_matters: String,
}

#[derive(Debug, Deserialize)]
struct GhPrView {
    files: Option<Vec<ChangedFile>>,
    comments: Option<Vec<GhComment>>,
    reviews: Option<Vec<GhReview>>,
}

#[derive(Debug, Deserialize)]
struct GhIssueView {
    title: String,
    body: String,
    author: Option<GhAuthor>,
    comments: Vec<GhComment>,
    labels: Vec<GhLabel>,
    state: String,
    url: String,
    #[serde(rename = "createdAt")]
    created_at: Option<String>,
    #[serde(rename = "closedAt")]
    closed_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhComment {
    author: Option<GhAuthor>,
    body: String,
    #[serde(rename = "createdAt")]
    created_at: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhReview {
    author: Option<GhAuthor>,
    body: String,
    #[serde(rename = "submittedAt")]
    submitted_at: Option<String>,
    state: String,
}

#[derive(Debug, Deserialize)]
struct GhPullRequest {
    number: u64,
    title: String,
    url: String,
    #[serde(rename = "closedAt")]
    closed_at: String,
    author: Option<GhAuthor>,
    labels: Option<Vec<GhLabel>>,
    body: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhAuthor {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhLabel {
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Normal,
    AddRepo,
    Date,
    ConfirmRemove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailTab {
    Summary,
    Files,
    Diff,
    Discussion,
    Issue,
    LlmReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPanel {
    PullRequests,
    Details,
    Diff,
}

impl DetailTab {
    fn next(self) -> Self {
        match self {
            Self::Summary => Self::Files,
            Self::Files => Self::Diff,
            Self::Diff => Self::Discussion,
            Self::Discussion => Self::Issue,
            Self::Issue => Self::LlmReport,
            Self::LlmReport => Self::Summary,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Summary => Self::LlmReport,
            Self::Files => Self::Summary,
            Self::Diff => Self::Files,
            Self::Discussion => Self::Diff,
            Self::Issue => Self::Discussion,
            Self::LlmReport => Self::Issue,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Summary => "Summary",
            Self::Files => "Files",
            Self::Diff => "Diff",
            Self::Discussion => "Discussion",
            Self::Issue => "Issue",
            Self::LlmReport => "LLM",
        }
    }
}

struct App {
    config: Config,
    store: Store,
    selected_repo: usize,
    date: NaiveDate,
    report: Option<Report>,
    selected_pr: usize,
    selected_file: usize,
    selected_comment: usize,
    collapsed_comments: HashSet<String>,
    generated_report_dates: HashSet<NaiveDate>,
    calendar_date: NaiveDate,
    detail_scroll: u16,
    diff_scroll: u16,
    detail_tab: DetailTab,
    focus_panel: FocusPanel,
    show_repo_panel: bool,
    show_pr_panel: bool,
    extras: HashMap<String, PrExtras>,
    repo_state: ListState,
    pr_state: ListState,
    mode: InputMode,
    input: String,
    status: String,
    loading: bool,
}

impl App {
    fn new() -> Result<Self> {
        let store = Store::new()?;
        let config = store.load_config()?;
        let today = Local::now().date_naive();
        let mut app = Self {
            config,
            store,
            selected_repo: 0,
            date: today,
            report: None,
            selected_pr: 0,
            selected_file: 0,
            selected_comment: 0,
            collapsed_comments: HashSet::new(),
            generated_report_dates: HashSet::new(),
            calendar_date: today,
            detail_scroll: 0,
            diff_scroll: 0,
            detail_tab: DetailTab::Summary,
            focus_panel: FocusPanel::Details,
            show_repo_panel: true,
            show_pr_panel: true,
            extras: HashMap::new(),
            repo_state: ListState::default(),
            pr_state: ListState::default(),
            mode: InputMode::Normal,
            input: String::new(),
            status: String::from("Press g to generate/load today's report."),
            loading: false,
        };
        app.ensure_selection();
        app.load_report();
        Ok(app)
    }

    fn ensure_selection(&mut self) {
        if self.config.repositories.is_empty() {
            self.config.repositories.push(DEFAULT_REPO.to_string());
        }
        if self.selected_repo >= self.config.repositories.len() {
            self.selected_repo = self.config.repositories.len().saturating_sub(1);
        }
        self.repo_state.select(Some(self.selected_repo));
        self.ensure_pr_selection();
    }

    fn ensure_pr_selection(&mut self) {
        let count = self
            .report
            .as_ref()
            .map(|report| report.pull_requests.len())
            .unwrap_or(0);
        if count == 0 {
            self.selected_pr = 0;
            self.selected_file = 0;
            self.selected_comment = 0;
            self.pr_state.select(None);
        } else {
            if self.selected_pr >= count {
                self.selected_pr = count.saturating_sub(1);
            }
            self.pr_state.select(Some(self.selected_pr));
        }
    }

    fn selected_pr(&self) -> Option<&PullRequest> {
        self.report
            .as_ref()
            .and_then(|report| report.pull_requests.get(self.selected_pr))
    }

    fn selected_file_path(&self) -> Option<&str> {
        self.visible_files()
            .get(self.selected_file)
            .map(|file| file.path.as_str())
    }

    fn selected_repo(&self) -> &str {
        &self.config.repositories[self.selected_repo]
    }

    fn next_repo(&mut self) {
        self.selected_repo = (self.selected_repo + 1) % self.config.repositories.len();
        self.repo_state.select(Some(self.selected_repo));
        self.detail_scroll = 0;
        self.selected_pr = 0;
        self.selected_file = 0;
        self.selected_comment = 0;
        self.load_report();
    }

    fn prev_repo(&mut self) {
        self.selected_repo = if self.selected_repo == 0 {
            self.config.repositories.len() - 1
        } else {
            self.selected_repo - 1
        };
        self.repo_state.select(Some(self.selected_repo));
        self.detail_scroll = 0;
        self.selected_pr = 0;
        self.selected_file = 0;
        self.selected_comment = 0;
        self.load_report();
    }

    fn open_date_picker(&mut self) {
        self.input = self.date.to_string();
        self.calendar_date = self.date;
        self.generated_report_dates = self
            .store
            .list_report_dates(self.selected_repo())
            .unwrap_or_default()
            .into_iter()
            .collect();
        self.mode = InputMode::Date;
        self.status = "Pick a report date with arrows/j/k/h/l, or type YYYY-MM-DD.".into();
    }

    fn move_calendar_date(&mut self, days: i64) {
        self.calendar_date = if days >= 0 {
            self.calendar_date
                .checked_add_days(Days::new(days as u64))
                .unwrap_or(self.calendar_date)
        } else {
            self.calendar_date
                .checked_sub_days(Days::new((-days) as u64))
                .unwrap_or(self.calendar_date)
        };
        self.input = self.calendar_date.to_string();
    }

    fn move_calendar_month(&mut self, months: i32) {
        let mut year = self.calendar_date.year();
        let mut month = self.calendar_date.month() as i32 + months;
        while month < 1 {
            month += 12;
            year -= 1;
        }
        while month > 12 {
            month -= 12;
            year += 1;
        }
        let day = self
            .calendar_date
            .day()
            .min(days_in_month(year, month as u32));
        if let Some(date) = NaiveDate::from_ymd_opt(year, month as u32, day) {
            self.calendar_date = date;
            self.input = date.to_string();
        }
    }

    fn apply_date(&mut self, date: NaiveDate) {
        self.date = date;
        self.detail_scroll = 0;
        self.selected_pr = 0;
        self.selected_file = 0;
        self.selected_comment = 0;
        self.load_report();
    }

    fn load_report(&mut self) {
        match self.store.load_report(self.selected_repo(), self.date) {
            Ok(Some(report)) => {
                self.status = format!("Loaded persisted report for {}.", self.date);
                self.report = Some(report);
                self.hydrate_cached_extras_for_report();
                self.ensure_pr_selection();
            }
            Ok(None) => {
                self.status = format!(
                    "No persisted report for {}. Press g to generate.",
                    self.date
                );
                self.report = None;
                self.ensure_pr_selection();
            }
            Err(err) => {
                self.status = format!("Failed to load persisted report for {}: {err:#}", self.date);
                self.report = None;
                self.ensure_pr_selection();
            }
        }
    }

    fn next_pr(&mut self) {
        let count = self
            .report
            .as_ref()
            .map(|report| report.pull_requests.len())
            .unwrap_or(0);
        if count > 0 {
            self.selected_pr = (self.selected_pr + 1) % count;
            self.selected_file = 0;
            self.selected_comment = 0;
            self.detail_scroll = 0;
            self.pr_state.select(Some(self.selected_pr));
            self.load_selected_pr_extras();
        }
    }

    fn prev_pr(&mut self) {
        let count = self
            .report
            .as_ref()
            .map(|report| report.pull_requests.len())
            .unwrap_or(0);
        if count > 0 {
            self.selected_pr = if self.selected_pr == 0 {
                count - 1
            } else {
                self.selected_pr - 1
            };
            self.selected_file = 0;
            self.selected_comment = 0;
            self.detail_scroll = 0;
            self.pr_state.select(Some(self.selected_pr));
            self.load_selected_pr_extras();
        }
    }

    fn next_detail_tab(&mut self) {
        self.detail_tab = self.detail_tab.next();
        self.selected_comment = 0;
        self.detail_scroll = 0;
        self.load_selected_pr_extras();
    }

    fn prev_detail_tab(&mut self) {
        self.detail_tab = self.detail_tab.prev();
        self.selected_comment = 0;
        self.detail_scroll = 0;
        self.load_selected_pr_extras();
    }

    fn visible_files(&self) -> Vec<&ChangedFile> {
        self.selected_extra()
            .and_then(|extras| extras.files.as_ref())
            .map(|files| {
                files
                    .iter()
                    .filter(|file| !self.is_file_ignored(&file.path))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn visible_file_paths(&self) -> Vec<String> {
        self.visible_files()
            .into_iter()
            .map(|file| file.path.clone())
            .collect()
    }

    fn is_file_ignored(&self, path: &str) -> bool {
        self.config
            .ignored_file_patterns
            .iter()
            .any(|pattern| file_pattern_matches(pattern, path))
    }

    fn ensure_selected_file(&mut self) {
        let count = self.visible_files().len();
        if count == 0 || self.selected_file >= count {
            self.selected_file = 0;
        }
    }

    fn next_file(&mut self) {
        let count = self.visible_files().len();
        if count > 0 {
            self.selected_file = (self.selected_file + 1) % count;
            self.align_file_scroll();
        }
    }

    fn prev_file(&mut self) {
        let count = self.visible_files().len();
        if count > 0 {
            self.selected_file = if self.selected_file == 0 {
                count - 1
            } else {
                self.selected_file - 1
            };
            self.align_file_scroll();
        }
    }

    fn align_file_scroll(&mut self) {
        self.detail_scroll = if self.detail_tab == DetailTab::Files {
            self.selected_file.saturating_sub(5) as u16
        } else {
            0
        };
    }

    fn scroll_detail_down(&mut self) {
        self.detail_scroll = self.detail_scroll.saturating_add(1);
    }

    fn scroll_detail_up(&mut self) {
        self.detail_scroll = self.detail_scroll.saturating_sub(1);
    }

    fn scroll_diff_down(&mut self) {
        self.diff_scroll = self.diff_scroll.saturating_add(1);
    }

    fn scroll_diff_up(&mut self) {
        self.diff_scroll = self.diff_scroll.saturating_sub(1);
    }

    fn comment_navigation_active(&self) -> bool {
        matches!(self.detail_tab, DetailTab::Discussion | DetailTab::Issue)
            && self.focus_panel == FocusPanel::Details
    }

    fn active_comment_count(&self) -> usize {
        match self.detail_tab {
            DetailTab::Discussion => self
                .selected_extra()
                .and_then(|extras| extras.discussion.as_ref())
                .map(|discussion| discussion.comments.len() + discussion.reviews.len())
                .unwrap_or(0),
            DetailTab::Issue => self
                .selected_extra()
                .and_then(|extras| extras.linked_issue.as_ref())
                .and_then(|issue| issue.as_ref())
                .map(|issue| issue.comments.len())
                .unwrap_or(0),
            _ => 0,
        }
    }

    fn ensure_selected_comment(&mut self) {
        let count = self.active_comment_count();
        if count == 0 || self.selected_comment >= count {
            self.selected_comment = 0;
        }
    }

    fn next_comment(&mut self) {
        let count = self.active_comment_count();
        if count > 0 {
            self.selected_comment = (self.selected_comment + 1) % count;
            self.align_comment_scroll();
        }
    }

    fn prev_comment(&mut self) {
        let count = self.active_comment_count();
        if count > 0 {
            self.selected_comment = if self.selected_comment == 0 {
                count - 1
            } else {
                self.selected_comment - 1
            };
            self.align_comment_scroll();
        }
    }

    fn toggle_selected_comment_collapse(&mut self) {
        let Some(key) = self.active_comment_key(self.selected_comment) else {
            return;
        };
        if !self.collapsed_comments.remove(&key) {
            self.collapsed_comments.insert(key);
        }
        self.align_comment_scroll();
    }

    fn active_comment_key(&self, index: usize) -> Option<String> {
        let pr = self.selected_pr()?;
        Some(format!(
            "{}#{}:{}:{}",
            self.selected_repo(),
            pr.number,
            self.detail_tab.title(),
            index
        ))
    }

    fn is_comment_collapsed(&self, index: usize) -> bool {
        self.active_comment_key(index)
            .map(|key| self.collapsed_comments.contains(&key))
            .unwrap_or(false)
    }

    fn align_comment_scroll(&mut self) {
        self.detail_scroll =
            comment_line_offset(self, self.selected_comment).saturating_sub(2) as u16;
    }

    fn focused_down(&mut self) {
        match self.focus_panel {
            FocusPanel::PullRequests => self.next_pr(),
            FocusPanel::Diff => self.scroll_diff_down(),
            FocusPanel::Details => match self.detail_tab {
                DetailTab::Files => self.next_file(),
                _ => self.scroll_detail_down(),
            },
        }
    }

    fn focused_up(&mut self) {
        match self.focus_panel {
            FocusPanel::PullRequests => self.prev_pr(),
            FocusPanel::Diff => self.scroll_diff_up(),
            FocusPanel::Details => match self.detail_tab {
                DetailTab::Files => self.prev_file(),
                _ => self.scroll_detail_up(),
            },
        }
    }

    fn normalize_focus(&mut self) {
        if !self.show_pr_panel && self.focus_panel == FocusPanel::PullRequests {
            self.focus_panel = FocusPanel::Details;
        }
        if !self.in_deep_review_mode() && self.focus_panel == FocusPanel::Diff {
            self.focus_panel = FocusPanel::Details;
        }
    }

    fn cycle_focus(&mut self) {
        self.focus_panel = if self.in_deep_review_mode() {
            match self.focus_panel {
                FocusPanel::Diff => FocusPanel::Details,
                _ => FocusPanel::Diff,
            }
        } else if self.show_pr_panel {
            match self.focus_panel {
                FocusPanel::PullRequests => FocusPanel::Details,
                _ => FocusPanel::PullRequests,
            }
        } else {
            FocusPanel::Details
        };
    }

    fn in_deep_review_mode(&self) -> bool {
        !self.show_repo_panel && !self.show_pr_panel
    }

    fn selected_extra_key(&self) -> Option<String> {
        self.selected_pr()
            .map(|pr| format!("{}#{}", self.selected_repo(), pr.number))
    }

    fn selected_extra(&self) -> Option<&PrExtras> {
        self.selected_extra_key()
            .and_then(|key| self.extras.get(&key))
    }

    fn hydrate_cached_extras_for_report(&mut self) {
        let Some(report) = &self.report else {
            return;
        };
        let repo = report.repo.clone();
        for pr in &report.pull_requests {
            let key = format!("{repo}#{}", pr.number);
            if self.extras.contains_key(&key) {
                continue;
            }
            if let Ok(Some(extras)) = self.store.load_pr_extras(&repo, pr.number) {
                self.extras.insert(key, extras);
            }
        }
    }

    fn load_selected_pr_extras(&mut self) {
        if self.detail_tab == DetailTab::Summary {
            return;
        }
        let Some(pr) = self.selected_pr().cloned() else {
            return;
        };
        let repo = self.selected_repo().to_string();
        let key = format!("{repo}#{}", pr.number);
        let mut extras = self
            .extras
            .remove(&key)
            .or_else(|| self.store.load_pr_extras(&repo, pr.number).ok().flatten())
            .unwrap_or_default();

        let result: Result<()> = (|| match self.detail_tab {
            DetailTab::Summary => Ok(()),
            DetailTab::Files => {
                if extras.files.is_none() {
                    extras.files = Some(fetch_pr_files(&repo, pr.number)?);
                    self.store.save_pr_extras(&repo, pr.number, &extras)?;
                }
                Ok(())
            }
            DetailTab::Diff => {
                ensure_diff_loaded(&mut extras, &repo, pr.number)?;
                self.store.save_pr_extras(&repo, pr.number, &extras)?;
                Ok(())
            }
            DetailTab::Discussion => {
                if extras.discussion.is_none() {
                    extras.discussion = Some(fetch_pr_discussion(&repo, pr.number)?);
                }
                if self.in_deep_review_mode() {
                    ensure_diff_loaded(&mut extras, &repo, pr.number)?;
                }
                self.store.save_pr_extras(&repo, pr.number, &extras)?;
                Ok(())
            }
            DetailTab::Issue => {
                if extras.linked_issue.is_none() {
                    let issue = find_linked_issue(&repo, pr.number, &pr.title, &pr.body)
                        .and_then(|linked| fetch_issue_details(&linked.repo, linked.number).ok());
                    extras.linked_issue = Some(issue);
                }
                if self.in_deep_review_mode() {
                    ensure_diff_loaded(&mut extras, &repo, pr.number)?;
                }
                self.store.save_pr_extras(&repo, pr.number, &extras)?;
                Ok(())
            }
            DetailTab::LlmReport => Ok(()),
        })();

        self.extras.insert(key, extras);
        self.ensure_selected_file();
        self.ensure_selected_comment();
        match result {
            Ok(()) => {
                self.status = format!("Loaded {} for #{}.", self.detail_tab.title(), pr.number)
            }
            Err(err) => {
                self.status = format!("Failed to load {}: {err:#}", self.detail_tab.title())
            }
        }
    }

    fn generate_llm_report(&mut self) {
        self.loading = true;
        let Some(pr) = self.selected_pr().cloned() else {
            self.status = "Select a PR before generating an LLM report.".into();
            self.loading = false;
            return;
        };
        let repo = self.selected_repo().to_string();
        let key = format!("{repo}#{}", pr.number);
        let mut extras = self
            .extras
            .remove(&key)
            .or_else(|| self.store.load_pr_extras(&repo, pr.number).ok().flatten())
            .unwrap_or_default();

        let result =
            generate_llm_pr_report(&self.config.llm, &repo, &pr, &mut extras).and_then(|report| {
                extras.llm_report = Some(report);
                self.store.save_pr_extras(&repo, pr.number, &extras)
            });
        self.extras.insert(key, extras);
        self.detail_tab = DetailTab::LlmReport;
        self.detail_scroll = 0;
        self.loading = false;
        match result {
            Ok(()) => self.status = format!("Generated LLM report for #{}.", pr.number),
            Err(err) => self.status = format!("Failed to generate LLM report: {err:#}"),
        }
    }

    fn generate_report(&mut self) {
        self.loading = true;
        let repo = self.selected_repo().to_string();
        let date = self.date;
        match generate_report(&repo, date).and_then(|report| {
            self.store.save_report(&report)?;
            Ok(report)
        }) {
            Ok(report) => {
                self.status = format!(
                    "Generated and persisted {} PR(s) for {repo} on {date}.",
                    report.pull_requests.len()
                );
                self.report = Some(report);
                self.hydrate_cached_extras_for_report();
                self.selected_pr = 0;
                self.selected_file = 0;
                self.selected_comment = 0;
                self.detail_scroll = 0;
                self.ensure_pr_selection();
            }
            Err(err) => {
                self.status = format!("Failed to generate report: {err:#}");
            }
        }
        self.loading = false;
    }

    fn add_repo(&mut self, repo: String) {
        let repo = repo
            .trim()
            .trim_start_matches("https://github.com/")
            .trim_end_matches('/');
        if !is_repo_slug(repo) {
            self.status = "Repository must look like owner/name.".into();
            return;
        }
        if self.config.repositories.iter().any(|r| r == repo) {
            self.status = format!("{repo} is already configured.");
            return;
        }
        self.config.repositories.push(repo.to_string());
        self.selected_repo = self.config.repositories.len() - 1;
        self.ensure_selection();
        if let Err(err) = self.store.save_config(&self.config) {
            self.status = format!("Added repo but failed to save config: {err:#}");
        } else {
            self.status = format!("Added {repo}.");
        }
        self.load_report();
    }

    fn remove_selected_repo(&mut self) {
        if self.config.repositories.len() <= 1 {
            self.status = "Keep at least one repository configured.".into();
            return;
        }
        let removed = self.config.repositories.remove(self.selected_repo);
        self.ensure_selection();
        if let Err(err) = self.store.save_config(&self.config) {
            self.status = format!("Removed repo but failed to save config: {err:#}");
        } else {
            self.status = format!("Removed {removed}.");
        }
        self.load_report();
    }
}

struct Store {
    root: PathBuf,
    db_path: PathBuf,
}

impl Store {
    fn new() -> Result<Self> {
        let root = dirs::data_local_dir()
            .or_else(dirs::home_dir)
            .ok_or_else(|| anyhow!("could not find a data directory"))?
            .join("tldr-tui");
        fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
        let store = Self {
            db_path: root.join("tldr-tui.duckdb"),
            root,
        };
        store.init_db()?;
        Ok(store)
    }

    fn connect(&self) -> Result<Connection> {
        Connection::open(&self.db_path)
            .with_context(|| format!("opening DuckDB database {}", self.db_path.display()))
    }

    fn init_db(&self) -> Result<()> {
        let conn = self.connect()?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS app_config (
                key VARCHAR PRIMARY KEY,
                value_json VARCHAR NOT NULL,
                updated_at VARCHAR NOT NULL
            );
            CREATE TABLE IF NOT EXISTS daily_reports (
                repo VARCHAR NOT NULL,
                report_date VARCHAR NOT NULL,
                report_json VARCHAR NOT NULL,
                generated_at VARCHAR NOT NULL,
                updated_at VARCHAR NOT NULL,
                PRIMARY KEY (repo, report_date)
            );
            CREATE TABLE IF NOT EXISTS pr_extras (
                repo VARCHAR NOT NULL,
                number UBIGINT NOT NULL,
                extras_json VARCHAR NOT NULL,
                updated_at VARCHAR NOT NULL,
                PRIMARY KEY (repo, number)
            );
            ",
        )
        .context("initializing DuckDB schema")
    }

    fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }

    fn load_config(&self) -> Result<Config> {
        let conn = self.connect()?;
        let json: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_config WHERE key = 'config'",
                [],
                |row| row.get(0),
            )
            .optional()
            .context("loading config from DuckDB")?;

        if let Some(json) = json {
            let mut config: Config =
                serde_json::from_str(&json).context("parsing DuckDB config")?;
            if config.repositories.is_empty() {
                config.repositories.push(DEFAULT_REPO.to_string());
            }
            return Ok(config);
        }

        let config = self.load_legacy_or_default_config()?;
        self.save_config(&config)?;
        Ok(config)
    }

    fn load_legacy_or_default_config(&self) -> Result<Config> {
        let path = self.config_path();
        if path.exists() {
            let contents =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            let mut config: Config = serde_json::from_str(&contents)
                .with_context(|| format!("parsing {}", path.display()))?;
            if config.repositories.is_empty() {
                config.repositories.push(DEFAULT_REPO.to_string());
            }
            Ok(config)
        } else {
            Ok(Config::default())
        }
    }

    fn save_config(&self, config: &Config) -> Result<()> {
        let conn = self.connect()?;
        let json = serde_json::to_string_pretty(config)?;
        conn.execute("DELETE FROM app_config WHERE key = 'config'", [])
            .context("clearing DuckDB config")?;
        conn.execute(
            "INSERT INTO app_config (key, value_json, updated_at) VALUES ('config', ?, ?)",
            params![json, Local::now().to_rfc3339()],
        )
        .context("writing config to DuckDB")?;
        Ok(())
    }

    fn load_report(&self, repo: &str, date: NaiveDate) -> Result<Option<Report>> {
        let conn = self.connect()?;
        let json: Option<String> = conn
            .query_row(
                "SELECT report_json FROM daily_reports WHERE repo = ? AND report_date = ?",
                params![repo, date.to_string()],
                |row| row.get(0),
            )
            .optional()
            .context("loading report from DuckDB")?;
        json.map(|json| serde_json::from_str(&json).context("parsing DuckDB report"))
            .transpose()
    }

    fn list_report_dates(&self, repo: &str) -> Result<Vec<NaiveDate>> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare("SELECT report_date FROM daily_reports WHERE repo = ? ORDER BY report_date")
            .context("preparing report date query")?;
        let dates = stmt
            .query_map(params![repo], |row| row.get::<_, String>(0))
            .context("querying report dates")?
            .filter_map(|date| date.ok())
            .filter_map(|date| NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok())
            .collect::<Vec<_>>();
        Ok(dates)
    }

    fn save_report(&self, report: &Report) -> Result<()> {
        let conn = self.connect()?;
        let json = serde_json::to_string_pretty(report)?;
        let date = report.date.to_string();
        conn.execute(
            "DELETE FROM daily_reports WHERE repo = ? AND report_date = ?",
            params![report.repo, date],
        )
        .context("clearing old DuckDB report")?;
        conn.execute(
            "INSERT INTO daily_reports (repo, report_date, report_json, generated_at, updated_at) VALUES (?, ?, ?, ?, ?)",
            params![
                report.repo,
                report.date.to_string(),
                json,
                report.generated_at,
                Local::now().to_rfc3339()
            ],
        )
        .context("writing report to DuckDB")?;
        Ok(())
    }

    fn load_pr_extras(&self, repo: &str, number: u64) -> Result<Option<PrExtras>> {
        let conn = self.connect()?;
        let json: Option<String> = conn
            .query_row(
                "SELECT extras_json FROM pr_extras WHERE repo = ? AND number = ?",
                params![repo, number],
                |row| row.get(0),
            )
            .optional()
            .context("loading PR extras from DuckDB")?;
        json.map(|json| serde_json::from_str(&json).context("parsing DuckDB PR extras"))
            .transpose()
    }

    fn save_pr_extras(&self, repo: &str, number: u64, extras: &PrExtras) -> Result<()> {
        let conn = self.connect()?;
        let json = serde_json::to_string_pretty(extras)?;
        conn.execute(
            "DELETE FROM pr_extras WHERE repo = ? AND number = ?",
            params![repo, number],
        )
        .context("clearing old DuckDB PR extras")?;
        conn.execute(
            "INSERT INTO pr_extras (repo, number, extras_json, updated_at) VALUES (?, ?, ?, ?)",
            params![repo, number, json, Local::now().to_rfc3339()],
        )
        .context("writing PR extras to DuckDB")?;
        Ok(())
    }
}

fn generate_report(repo: &str, date: NaiveDate) -> Result<Report> {
    let output = Command::new("gh")
        .args([
            "search",
            "prs",
            "--repo",
            repo,
            "--merged",
            "--merged-at",
            &date.to_string(),
            "--limit",
            "200",
            "--json",
            "number,title,url,author,body,closedAt,labels",
        ])
        .output()
        .context("running gh search prs (is gh installed and authenticated?)")?;

    if !output.status.success() {
        return Err(anyhow!(
            "gh failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let gh_prs: Vec<GhPullRequest> =
        serde_json::from_slice(&output.stdout).context("parsing gh JSON")?;
    let mut prs: Vec<PullRequest> = gh_prs
        .into_iter()
        .map(|pr| PullRequest {
            number: pr.number,
            title: pr.title,
            url: pr.url,
            author: pr
                .author
                .map(|a| a.login)
                .unwrap_or_else(|| "unknown".into()),
            closed_at: pr.closed_at,
            labels: pr
                .labels
                .unwrap_or_default()
                .into_iter()
                .map(|label| label.name)
                .collect(),
            body: pr.body.unwrap_or_default(),
        })
        .collect();
    prs.sort_by(|a, b| a.closed_at.cmp(&b.closed_at));

    let markdown = render_markdown_report(repo, date, &prs);
    Ok(Report {
        repo: repo.to_string(),
        date,
        generated_at: Local::now().to_rfc3339(),
        pull_requests: prs,
        markdown,
    })
}

fn generate_llm_pr_report(
    config: &LlmConfig,
    repo: &str,
    pr: &PullRequest,
    extras: &mut PrExtras,
) -> Result<LlmPrReport> {
    ensure_diff_loaded(extras, repo, pr.number)?;
    if extras.discussion.is_none() {
        extras.discussion = Some(
            fetch_pr_discussion(repo, pr.number).unwrap_or(PrDiscussion {
                comments: Vec::new(),
                reviews: Vec::new(),
            }),
        );
    }
    if extras.linked_issue.is_none() {
        let issue = find_linked_issue(repo, pr.number, &pr.title, &pr.body)
            .and_then(|linked| fetch_issue_details(&linked.repo, linked.number).ok());
        extras.linked_issue = Some(issue);
    }

    let prompt = build_llm_report_prompt(repo, pr, extras);
    let mut report = call_llm_report(config, &prompt)?;
    report.generated_at = Local::now().to_rfc3339();
    report.model = config.model.clone();
    Ok(report)
}

fn build_llm_report_prompt(repo: &str, pr: &PullRequest, extras: &PrExtras) -> String {
    let files = extras
        .files
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .take(80)
        .map(|file| format!("- {} (+{} -{})", file.path, file.additions, file.deletions))
        .collect::<Vec<_>>()
        .join("\n");
    let diff = truncate_for_prompt(extras.diff.as_deref().unwrap_or(""), 35_000);
    let discussion = extras
        .discussion
        .as_ref()
        .map(format_discussion_for_prompt)
        .unwrap_or_default();
    let issue = extras
        .linked_issue
        .as_ref()
        .and_then(|issue| issue.as_ref())
        .map(format_issue_for_prompt)
        .unwrap_or_default();

    format!(
        r#"You are writing an insightful PR impact report for a database system.

Audience:
- The reader understands databases: query planning, optimization, execution, storage, transactions, indexes, vectorized operators, etc.
- The reader does not necessarily know this repository or this PR.

Use only the provided evidence. If something is uncertain, say so.

Focus on:
1. What changed.
2. Which database subsystem this belongs to.
3. Why this subsystem matters.
4. Whether this is user-visible, performance-related, internal, extension/developer-facing, or test-only.
5. Possible downstream effects on other components.
6. What a reviewer or maintainer should pay attention to.

Avoid generic summaries and avoid overclaiming. Return ONLY valid JSON matching this schema:
{{
  "headline": "string",
  "one_sentence_summary": "string",
  "subsystems": ["string"],
  "change_kind": "bug_fix | feature | refactor | perf | docs | tests | infra | mixed | unclear",
  "user_visible": {{ "classification": "end_user | developer_api | internal | test_only | unclear", "explanation": "string" }},
  "database_context": [{{ "concept": "string", "explanation": "string", "relation_to_pr": "string" }}],
  "impact": {{ "correctness": "string", "performance": "string", "compatibility": "string", "maintainability": "string" }},
  "downstream_effects": ["string"],
  "review_focus": ["string"],
  "notable_files": [{{ "path": "string", "why_it_matters": "string" }}],
  "confidence": "high | medium | low",
  "missing_evidence": ["string"],
  "generated_at": "",
  "model": ""
}}

Repository: {repo}
PR: #{number} {title}
Author: @{author}
Closed/Merged: {closed_at}
Labels: {labels}
URL: {url}

PR body:
{body}

Changed files:
{files}

Linked issue/context:
{issue}

Discussion/reviews:
{discussion}

Diff excerpt:
{diff}
"#,
        repo = repo,
        number = pr.number,
        title = pr.title,
        author = pr.author,
        closed_at = pr.closed_at,
        labels = pr.labels.join(", "),
        url = pr.url,
        body = truncate_for_prompt(&clean_body(&pr.body), 8_000),
        files = files,
        issue = truncate_for_prompt(&issue, 10_000),
        discussion = truncate_for_prompt(&discussion, 10_000),
        diff = diff,
    )
}

fn format_discussion_for_prompt(discussion: &PrDiscussion) -> String {
    let mut parts = Vec::new();
    for comment in discussion.comments.iter().take(20) {
        parts.push(format!(
            "Comment by @{} at {}:\n{}",
            comment.author,
            comment
                .created_at
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            truncate_for_prompt(&clean_body(&comment.body), 1_500)
        ));
    }
    for review in discussion.reviews.iter().take(20) {
        parts.push(format!(
            "Review {} by @{} at {}:\n{}",
            review.state,
            review.author,
            review
                .submitted_at
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            truncate_for_prompt(&clean_body(&review.body), 1_500)
        ));
    }
    parts.join("\n\n")
}

fn format_issue_for_prompt(issue: &IssueDetails) -> String {
    format!(
        "Issue #{} {} ({}) by @{}\nLabels: {}\nURL: {}\n\n{}",
        issue.number,
        issue.title,
        issue.state,
        issue.author,
        issue.labels.join(", "),
        issue.url,
        clean_body(&issue.body)
    )
}

fn call_llm_report(config: &LlmConfig, prompt: &str) -> Result<LlmPrReport> {
    if config.provider != "openai-compatible" {
        return Err(anyhow!(
            "unsupported LLM provider '{}'; currently implemented: openai-compatible",
            config.provider
        ));
    }
    let api_key = std::env::var(&config.api_key_env)
        .with_context(|| format!("missing API key env var {}", config.api_key_env))?;
    let body = json!({
        "model": config.model,
        "messages": [
            {"role": "system", "content": "You produce strict JSON PR impact reports for database-system maintainers."},
            {"role": "user", "content": prompt}
        ],
        "temperature": 0.2
    });
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .context("building LLM HTTP client")?
        .post(&config.endpoint)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .context("calling LLM provider")?;
    let status = response.status();
    let response_text = response.text().context("reading LLM provider response")?;
    if !status.is_success() {
        return Err(anyhow!(
            "LLM provider returned HTTP {}: {}",
            status,
            truncate_for_prompt(&response_text, 2_000)
        ));
    }

    let value: serde_json::Value = serde_json::from_str(&response_text).with_context(|| {
        format!(
            "parsing LLM response JSON: {}",
            truncate_for_prompt(&response_text, 1_000)
        )
    })?;
    let content = value
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(|content| content.as_str())
        .ok_or_else(|| {
            anyhow!(
                "LLM response did not contain choices[0].message.content: {}",
                truncate_for_prompt(&value.to_string(), 1_500)
            )
        })?;
    parse_llm_report(content)
}

fn parse_llm_report(content: &str) -> Result<LlmPrReport> {
    let trimmed = content.trim();
    let unfenced = if trimmed.starts_with("```") {
        trimmed
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim()
    } else {
        trimmed
    };
    let json_text = if let (Some(start), Some(end)) = (unfenced.find('{'), unfenced.rfind('}')) {
        &unfenced[start..=end]
    } else {
        unfenced
    };
    serde_json::from_str(json_text).with_context(|| {
        format!(
            "parsing LLM report JSON from content: {}",
            truncate_for_prompt(content, 1_500)
        )
    })
}

fn truncate_for_prompt(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in text.chars().take(max_chars) {
        out.push(ch);
    }
    if text.chars().count() > max_chars {
        out.push_str("\n...[truncated]");
    }
    out
}

fn fetch_pr_files(repo: &str, number: u64) -> Result<Vec<ChangedFile>> {
    let output = Command::new("gh")
        .args([
            "pr",
            "view",
            &number.to_string(),
            "--repo",
            repo,
            "--json",
            "files",
        ])
        .output()
        .context("running gh pr view")?;

    if !output.status.success() {
        return Err(anyhow!(
            "gh failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let view: GhPrView =
        serde_json::from_slice(&output.stdout).context("parsing gh PR files JSON")?;
    Ok(view.files.unwrap_or_default())
}

fn fetch_pr_discussion(repo: &str, number: u64) -> Result<PrDiscussion> {
    let output = Command::new("gh")
        .args([
            "pr",
            "view",
            &number.to_string(),
            "--repo",
            repo,
            "--json",
            "comments,reviews",
        ])
        .output()
        .context("running gh pr view for discussion")?;

    if !output.status.success() {
        return Err(anyhow!(
            "gh failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let view: GhPrView =
        serde_json::from_slice(&output.stdout).context("parsing PR discussion JSON")?;
    Ok(PrDiscussion {
        comments: view
            .comments
            .unwrap_or_default()
            .into_iter()
            .map(comment_from_gh)
            .collect(),
        reviews: view
            .reviews
            .unwrap_or_default()
            .into_iter()
            .map(review_from_gh)
            .collect(),
    })
}

fn ensure_diff_loaded(extras: &mut PrExtras, repo: &str, number: u64) -> Result<()> {
    if extras.files.is_none() {
        extras.files = Some(fetch_pr_files(repo, number)?);
    }
    let has_legacy_terminal_output = extras
        .diff
        .as_deref()
        .map(|diff| diff.contains('\u{1b}'))
        .unwrap_or(false);
    if extras.diff.is_none() || has_legacy_terminal_output {
        extras.diff = Some(fetch_pr_diff(repo, number)?);
    }
    Ok(())
}

fn fetch_pr_diff(repo: &str, number: u64) -> Result<String> {
    let output = Command::new("gh")
        .args(["pr", "diff", &number.to_string(), "--repo", repo])
        .output()
        .context("running gh pr diff")?;

    if !output.status.success() {
        return Err(anyhow!(
            "gh failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn fetch_issue_details(repo: &str, number: u64) -> Result<IssueDetails> {
    let output = Command::new("gh")
        .args([
            "issue",
            "view",
            &number.to_string(),
            "--repo",
            repo,
            "--json",
            "title,body,author,comments,labels,state,url,createdAt,closedAt",
        ])
        .output()
        .context("running gh issue view")?;

    if !output.status.success() {
        return Err(anyhow!(
            "gh failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let view: GhIssueView = serde_json::from_slice(&output.stdout).context("parsing issue JSON")?;
    Ok(IssueDetails {
        repo: repo.to_string(),
        number,
        title: view.title,
        body: view.body,
        author: view
            .author
            .map(|author| author.login)
            .unwrap_or_else(|| "unknown".to_string()),
        state: view.state,
        url: view.url,
        labels: view.labels.into_iter().map(|label| label.name).collect(),
        created_at: view.created_at,
        closed_at: view.closed_at,
        comments: view.comments.into_iter().map(comment_from_gh).collect(),
    })
}

fn comment_from_gh(comment: GhComment) -> Comment {
    Comment {
        author: comment
            .author
            .map(|author| author.login)
            .unwrap_or_else(|| "unknown".to_string()),
        body: comment.body,
        created_at: comment.created_at,
        url: comment.url,
    }
}

fn review_from_gh(review: GhReview) -> Review {
    Review {
        author: review
            .author
            .map(|author| author.login)
            .unwrap_or_else(|| "unknown".to_string()),
        body: review.body,
        submitted_at: review.submitted_at,
        state: review.state,
    }
}

fn render_markdown_report(repo: &str, date: NaiveDate, prs: &[PullRequest]) -> String {
    let mut out = String::new();
    out.push_str(&format!("# TLDR for {repo} on {date}\n\n"));
    out.push_str(&format!("Generated from merged GitHub pull requests.\n\n"));
    out.push_str(&format!("## Summary\n\n- Merged PRs: {}\n", prs.len()));
    let unique_authors = {
        let mut authors = prs.iter().map(|pr| pr.author.as_str()).collect::<Vec<_>>();
        authors.sort_unstable();
        authors.dedup();
        authors
    };
    out.push_str(&format!("- Contributors: {}\n\n", unique_authors.len()));

    if prs.is_empty() {
        out.push_str("No merged pull requests were found for this date.\n");
        return out;
    }

    out.push_str("## Highlights\n\n");
    for pr in prs.iter().take(20) {
        let labels = if pr.labels.is_empty() {
            String::new()
        } else {
            format!(" [{}]", pr.labels.join(", "))
        };
        out.push_str(&format!(
            "- #{} {} — @{}{}\n",
            pr.number, pr.title, pr.author, labels
        ));
    }
    if prs.len() > 20 {
        out.push_str(&format!("- …and {} more.\n", prs.len() - 20));
    }

    out.push_str("\n## Pull requests\n\n");
    for pr in prs {
        out.push_str(&format!("### #{} {}\n", pr.number, pr.title));
        out.push_str(&format!("- Author: @{}\n", pr.author));
        out.push_str(&format!("- Merged/closed: {}\n", pr.closed_at));
        if !pr.labels.is_empty() {
            out.push_str(&format!("- Labels: {}\n", pr.labels.join(", ")));
        }
        out.push_str(&format!("- URL: {}\n", pr.url));
        let body = summarize_body(&pr.body);
        if !body.is_empty() {
            out.push_str(&format!("\n{}\n", body));
        }
        out.push('\n');
    }
    out
}

fn summarize_body(body: &str) -> String {
    let cleaned = clean_body(body)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("\n");
    if cleaned.len() > 700 {
        format!("{}…", &cleaned[..700])
    } else {
        cleaned
    }
}

fn clean_body(body: &str) -> String {
    body.lines()
        .filter(|line| !line.trim_start().starts_with("<!--"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_repo_slug(repo: &str) -> bool {
    let mut parts = repo.split('/');
    matches!((parts.next(), parts.next(), parts.next()), (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty())
}

fn find_linked_issue(
    default_repo: &str,
    pr_number: u64,
    title: &str,
    body: &str,
) -> Option<LinkedIssue> {
    static ISSUE_REFS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:fixe[sd]?|close[sd]?|resolve[sd]?|refs?|see)?\s*(?:https://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/(?:issues|pull)/(\d+)|(?:(?:([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)#)|#)(\d+))")
            .expect("valid issue reference regex")
    });

    let text = format!("{title}\n{body}");
    ISSUE_REFS.captures_iter(&text).find_map(|captures| {
        let repo = captures
            .get(1)
            .or_else(|| captures.get(3))
            .map(|repo| repo.as_str().to_string())
            .unwrap_or_else(|| default_repo.to_string());
        let number = captures
            .get(2)
            .or_else(|| captures.get(4))?
            .as_str()
            .parse::<u64>()
            .ok()?;
        if repo == default_repo && number == pr_number {
            None
        } else {
            Some(LinkedIssue { repo, number })
        }
    })
}

fn file_pattern_matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let path = path.trim_start_matches("./");

    match pattern {
        "*.test" => path.ends_with(".test"),
        "*.test.*" => path.contains(".test."),
        "test/**" => path.starts_with("test/"),
        "**/test/**" => path.contains("/test/"),
        _ if pattern.starts_with("*.") => path.ends_with(&pattern[1..]),
        _ if pattern.ends_with("/**") => {
            let dir = pattern.trim_end_matches("/**").trim_start_matches("**/");
            path.starts_with(&format!("{dir}/")) || path.contains(&format!("/{dir}/"))
        }
        _ => path == pattern,
    }
}

fn main() -> Result<()> {
    let mut app = App::new()?;
    let mut terminal = setup_terminal()?;
    let result = run(&mut terminal, &mut app);
    restore_terminal(&mut terminal)?;
    if let Err(err) = result {
        eprintln!("{err:#}");
    }
    Ok(())
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("creating terminal")
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn run(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    let tick_rate = Duration::from_millis(200);
    let mut last_tick = Instant::now();
    loop {
        terminal.draw(|frame| ui(frame, app))?;

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                if app.mode == InputMode::Normal && key.code == KeyCode::Char('g') {
                    generate_report_with_ui(terminal, app)?;
                    continue;
                }
                if app.mode == InputMode::Normal && key.code == KeyCode::Char('L') {
                    generate_llm_report_with_ui(terminal, app)?;
                    continue;
                }
                if handle_key(app, key)? {
                    return Ok(());
                }
            }
        }
        if last_tick.elapsed() >= tick_rate {
            last_tick = Instant::now();
        }
    }
}

fn generate_report_with_ui(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
) -> Result<()> {
    let repo = app.selected_repo().to_string();
    let date = app.date;
    app.loading = true;
    app.status = format!("Generating base report for {repo} on {date}…");
    terminal.draw(|frame| ui(frame, app))?;

    let result: Result<()> = (|| {
        let report = generate_report(&repo, date)?;
        app.store.save_report(&report)?;
        let total = report.pull_requests.len();
        app.report = Some(report);
        app.hydrate_cached_extras_for_report();
        app.selected_pr = 0;
        app.selected_file = 0;
        app.selected_comment = 0;
        app.detail_scroll = 0;
        app.ensure_pr_selection();

        if total == 0 {
            app.status = format!("Generated empty report for {repo} on {date}.");
            terminal.draw(|frame| ui(frame, app))?;
            return Ok(());
        }

        let prs = app
            .report
            .as_ref()
            .map(|report| report.pull_requests.clone())
            .unwrap_or_default();
        let mut failures = Vec::new();

        for (idx, pr) in prs.iter().enumerate() {
            app.selected_pr = idx;
            app.selected_file = 0;
            app.selected_comment = 0;
            app.pr_state.select(Some(idx));
            app.status = format!(
                "Hydrating PR {}/{}: #{} loading cached extras…",
                idx + 1,
                total,
                pr.number
            );
            terminal.draw(|frame| ui(frame, app))?;

            let key = format!("{repo}#{}", pr.number);
            let mut extras = app
                .extras
                .remove(&key)
                .or_else(|| app.store.load_pr_extras(&repo, pr.number).ok().flatten())
                .unwrap_or_default();

            app.status = format!(
                "Hydrating PR {}/{}: #{} fetching files/diff…",
                idx + 1,
                total,
                pr.number
            );
            terminal.draw(|frame| ui(frame, app))?;
            if let Err(err) = ensure_diff_loaded(&mut extras, &repo, pr.number) {
                failures.push(format!("#{} files/diff: {err:#}", pr.number));
            }

            app.status = format!(
                "Hydrating PR {}/{}: #{} fetching discussion…",
                idx + 1,
                total,
                pr.number
            );
            terminal.draw(|frame| ui(frame, app))?;
            if extras.discussion.is_none() {
                match fetch_pr_discussion(&repo, pr.number) {
                    Ok(discussion) => extras.discussion = Some(discussion),
                    Err(err) => failures.push(format!("#{} discussion: {err:#}", pr.number)),
                }
            }

            app.status = format!(
                "Hydrating PR {}/{}: #{} fetching linked issue…",
                idx + 1,
                total,
                pr.number
            );
            terminal.draw(|frame| ui(frame, app))?;
            if extras.linked_issue.is_none() {
                let issue = find_linked_issue(&repo, pr.number, &pr.title, &pr.body)
                    .and_then(|linked| fetch_issue_details(&linked.repo, linked.number).ok());
                extras.linked_issue = Some(issue);
            }

            app.store.save_pr_extras(&repo, pr.number, &extras)?;
            app.extras.insert(key, extras);
        }

        if failures.is_empty() {
            app.status = format!(
                "Generated report and hydrated {} PR(s) for {repo} on {date}.",
                total
            );
        } else {
            app.status = format!(
                "Generated report and hydrated {} PR(s) with {} warning(s): {}",
                total,
                failures.len(),
                failures.into_iter().take(3).collect::<Vec<_>>().join("; ")
            );
        }
        Ok(())
    })();

    app.loading = false;
    if let Err(err) = result {
        app.status = format!("Failed to generate report: {err:#}");
    }
    terminal.draw(|frame| ui(frame, app))?;
    Ok(())
}

fn generate_llm_report_with_ui(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
) -> Result<()> {
    let Some(pr) = app.selected_pr().cloned() else {
        app.status = "Select a PR before generating an LLM report.".into();
        app.loading = false;
        return Ok(());
    };

    let repo = app.selected_repo().to_string();
    let key = format!("{repo}#{}", pr.number);
    app.detail_tab = DetailTab::LlmReport;
    app.detail_scroll = 0;
    app.loading = true;

    set_llm_stage(
        terminal,
        app,
        format!("LLM 1/6: loading cached PR context for #{}…", pr.number),
    )?;
    let mut extras = app
        .extras
        .remove(&key)
        .or_else(|| app.store.load_pr_extras(&repo, pr.number).ok().flatten())
        .unwrap_or_default();

    let result: Result<()> = (|| {
        set_llm_stage(
            terminal,
            app,
            "LLM 2/6: fetching changed files and diff…".to_string(),
        )?;
        ensure_diff_loaded(&mut extras, &repo, pr.number)?;

        set_llm_stage(
            terminal,
            app,
            "LLM 3/6: fetching discussion/review context…".to_string(),
        )?;
        if extras.discussion.is_none() {
            match fetch_pr_discussion(&repo, pr.number) {
                Ok(discussion) => extras.discussion = Some(discussion),
                Err(err) => {
                    app.status = format!(
                        "LLM 3/6: discussion unavailable ({err:#}); continuing without it…"
                    );
                    terminal.draw(|frame| ui(frame, app))?;
                }
            }
        }

        set_llm_stage(
            terminal,
            app,
            "LLM 4/6: fetching linked issue context…".to_string(),
        )?;
        if extras.linked_issue.is_none() {
            let issue = find_linked_issue(&repo, pr.number, &pr.title, &pr.body)
                .and_then(|linked| fetch_issue_details(&linked.repo, linked.number).ok());
            extras.linked_issue = Some(issue);
        }

        set_llm_stage(
            terminal,
            app,
            format!(
                "LLM 5/6: calling {} ({})…",
                app.config.llm.provider, app.config.llm.model
            ),
        )?;
        let prompt = build_llm_report_prompt(&repo, &pr, &extras);
        let mut report = call_llm_report(&app.config.llm, &prompt)?;
        report.generated_at = Local::now().to_rfc3339();
        report.model = app.config.llm.model.clone();
        extras.llm_report = Some(report);

        set_llm_stage(
            terminal,
            app,
            "LLM 6/6: saving generated report…".to_string(),
        )?;
        app.store.save_pr_extras(&repo, pr.number, &extras)?;
        Ok(())
    })();

    app.extras.insert(key, extras);
    app.loading = false;
    app.detail_tab = DetailTab::LlmReport;
    app.detail_scroll = 0;
    match result {
        Ok(()) => app.status = format!("Generated LLM report for #{}.", pr.number),
        Err(err) => {
            app.status = format!("Failed to generate LLM report for #{}: {err:#}", pr.number)
        }
    }
    terminal.draw(|frame| ui(frame, app))?;
    Ok(())
}

fn set_llm_stage(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    status: String,
) -> Result<()> {
    app.status = status;
    terminal.draw(|frame| ui(frame, app))?;
    Ok(())
}

fn handle_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    match app.mode {
        InputMode::Normal => match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(true),
            KeyCode::Char('g') => app.generate_report(),
            KeyCode::Char('L') => app.generate_llm_report(),
            KeyCode::Char('p') => {
                app.show_repo_panel = !app.show_repo_panel;
                app.normalize_focus();
            }
            KeyCode::Enter | KeyCode::Char('o') => {
                app.show_pr_panel = !app.show_pr_panel;
                app.normalize_focus();
            }
            KeyCode::Char('f') => app.cycle_focus(),
            KeyCode::Tab => app.next_detail_tab(),
            KeyCode::BackTab => app.prev_detail_tab(),
            KeyCode::Char('a') => {
                app.input.clear();
                app.mode = InputMode::AddRepo;
                app.status = "Enter repository as owner/name.".into();
            }
            KeyCode::Char('r') => {
                app.input.clear();
                app.mode = InputMode::ConfirmRemove;
                app.status = "Remove selected repository? Press y to confirm.".into();
            }
            KeyCode::Char('d') => app.open_date_picker(),
            KeyCode::Down | KeyCode::Char('j') => app.focused_down(),
            KeyCode::Up | KeyCode::Char('k') => app.focused_up(),
            KeyCode::Char('n') if app.comment_navigation_active() => app.next_comment(),
            KeyCode::Char('N') if app.comment_navigation_active() => app.prev_comment(),
            KeyCode::Char('c') if app.comment_navigation_active() => {
                app.toggle_selected_comment_collapse()
            }
            KeyCode::Char('n') => app.next_file(),
            KeyCode::Char('N') => app.prev_file(),
            KeyCode::Char(']') => app.next_repo(),
            KeyCode::Char('[') => app.prev_repo(),
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.store.save_config(&app.config)?;
                app.status = "Saved config.".into();
            }
            _ => {}
        },
        InputMode::AddRepo => match key.code {
            KeyCode::Esc => app.mode = InputMode::Normal,
            KeyCode::Enter => {
                let repo = std::mem::take(&mut app.input);
                app.mode = InputMode::Normal;
                app.add_repo(repo);
            }
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Char(c) => app.input.push(c),
            _ => {}
        },
        InputMode::Date => match key.code {
            KeyCode::Esc => app.mode = InputMode::Normal,
            KeyCode::Enter => {
                match NaiveDate::parse_from_str(&app.input, "%Y-%m-%d") {
                    Ok(date) => app.apply_date(date),
                    Err(_) => app.status = "Invalid date. Use YYYY-MM-DD.".into(),
                }
                app.mode = InputMode::Normal;
            }
            KeyCode::Left | KeyCode::Char('h') => app.move_calendar_date(-1),
            KeyCode::Right | KeyCode::Char('l') => app.move_calendar_date(1),
            KeyCode::Up | KeyCode::Char('k') => app.move_calendar_date(-7),
            KeyCode::Down | KeyCode::Char('j') => app.move_calendar_date(7),
            KeyCode::PageUp => app.move_calendar_month(-1),
            KeyCode::PageDown => app.move_calendar_month(1),
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Char(c) => app.input.push(c),
            _ => {}
        },
        InputMode::ConfirmRemove => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                app.mode = InputMode::Normal;
                app.remove_selected_repo();
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                app.mode = InputMode::Normal;
                app.status = "Remove cancelled.".into();
            }
            _ => {}
        },
    }
    Ok(false)
}

fn ui(frame: &mut Frame, app: &mut App) {
    let main = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(3),
        ])
        .split(frame.area());

    let title = Paragraph::new(Line::from(vec![
        Span::styled(
            "tldr-tui",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  repo: {}  date: {}",
            app.selected_repo(),
            app.date
        )),
    ]))
    .block(Block::default().borders(Borders::ALL));
    frame.render_widget(title, main[0]);

    let (repo_area, pr_area, details_area) =
        layout_body(main[1], app.show_repo_panel, app.show_pr_panel);

    if let Some(area) = repo_area {
        let items = app
            .config
            .repositories
            .iter()
            .map(|repo| ListItem::new(repo.as_str()))
            .collect::<Vec<_>>();
        let repos = List::new(items)
            .block(
                Block::default()
                    .title("Repositories  [ / ]  p hide")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            )
            .highlight_style(Style::default().bg(Color::Blue).fg(Color::White));
        frame.render_stateful_widget(repos, area, &mut app.repo_state);
    }

    if let Some(area) = pr_area {
        let pr_items = app
            .report
            .as_ref()
            .map(|report| {
                report
                    .pull_requests
                    .iter()
                    .map(|pr| pr_list_item(app, pr))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| vec![ListItem::new("No report loaded. Press g to generate.")]);
        let prs = List::new(pr_items)
            .block(focused_block(
                "Merged PRs  ↑/↓  Enter hide".to_string(),
                app.focus_panel == FocusPanel::PullRequests,
            ))
            .highlight_symbol("▸ ")
            .highlight_style(
                Style::default()
                    .bg(Color::DarkGray)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_stateful_widget(prs, area, &mut app.pr_state);
    }

    if app.in_deep_review_mode() {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(33), Constraint::Percentage(67)])
            .split(details_area);
        let detail_text = selected_review_context_text(app);
        let details = Paragraph::new(detail_text)
            .block(focused_block(
                review_context_title(app),
                app.focus_panel == FocusPanel::Details,
            ))
            .style(Style::default().fg(Color::Gray).bg(Color::Black))
            .wrap(Wrap { trim: false })
            .scroll((app.detail_scroll, 0));
        frame.render_widget(details, split[0]);

        let diff = Paragraph::new(selected_pr_diff_text(app))
            .block(focused_block(
                "Diff  f focus  j/k scroll".to_string(),
                app.focus_panel == FocusPanel::Diff,
            ))
            .style(Style::default().fg(Color::Gray).bg(Color::Black))
            .wrap(Wrap { trim: false })
            .scroll((app.diff_scroll, 0));
        frame.render_widget(diff, split[1]);
    } else {
        let detail_text = selected_pr_detail_text(app);
        let details = Paragraph::new(detail_text)
            .block(focused_block(
                detail_title(app),
                app.focus_panel == FocusPanel::Details,
            ))
            .style(Style::default().fg(Color::Gray).bg(Color::Black))
            .wrap(Wrap { trim: false })
            .scroll((app.detail_scroll, 0));
        frame.render_widget(details, details_area);
    }

    let help = match app.mode {
        InputMode::Normal => "g generate | Shift-L LLM report | Tab panel | f focus | j/k focused panel | ↑/↓ PR | n/N file/comment | q quit",
        InputMode::AddRepo => "Add repo: Enter to save, Esc to cancel",
        InputMode::Date => "Date picker: arrows/jkhl move, PgUp/PgDn month, type YYYY-MM-DD, Enter apply, Esc cancel",
        InputMode::ConfirmRemove => "Confirm remove: y / n",
    };
    let status_text = if app.loading {
        format!("{help}\n⏳ {}", app.status)
    } else {
        format!("{help}\n{}", app.status)
    };
    let status = Paragraph::new(status_text).block(Block::default().borders(Borders::ALL));
    frame.render_widget(status, main[2]);

    match app.mode {
        InputMode::AddRepo => render_input_popup(frame, app),
        InputMode::Date => render_date_picker(frame, app),
        InputMode::ConfirmRemove => render_confirm_popup(frame, app),
        InputMode::Normal => {}
    }
}

fn layout_body(area: Rect, show_repo: bool, show_pr: bool) -> (Option<Rect>, Option<Rect>, Rect) {
    match (show_repo, show_pr) {
        (true, true) => {
            let chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(20),
                    Constraint::Percentage(38),
                    Constraint::Percentage(42),
                ])
                .split(area);
            (Some(chunks[0]), Some(chunks[1]), chunks[2])
        }
        (false, true) => {
            let chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
                .split(area);
            (None, Some(chunks[0]), chunks[1])
        }
        (true, false) => {
            let chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(20), Constraint::Percentage(80)])
                .split(area);
            (Some(chunks[0]), None, chunks[1])
        }
        (false, false) => (None, None, area),
    }
}

fn focused_block(title: String, focused: bool) -> Block<'static> {
    let border_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    Block::default()
        .title(format!(
            "{title}  [{}]",
            if focused { "focused" } else { "f focus" }
        ))
        .borders(Borders::ALL)
        .border_style(border_style)
}

fn review_context_title(app: &App) -> String {
    let tab = if app.detail_tab == DetailTab::Diff {
        "Discussion"
    } else {
        app.detail_tab.title()
    };
    format!("{tab}  f focus  j/k scroll")
}

fn detail_title(app: &App) -> String {
    let pr = app
        .selected_pr()
        .map(|pr| format!("#{} {}", pr.number, pr.title))
        .unwrap_or_else(|| "no PR selected".to_string());
    let pr_panel_hint = if app.show_pr_panel {
        "Enter hide PRs"
    } else {
        "Enter show PRs"
    };
    let file = app
        .selected_file_path()
        .map(|path| format!(" — file: {path}"))
        .unwrap_or_default();
    format!(
        "PR details — {} — {pr}{file} — {pr_panel_hint}",
        app.detail_tab.title()
    )
}

fn render_input_popup(frame: &mut Frame, app: &App) {
    let title = match app.mode {
        InputMode::AddRepo => "Add repository",
        InputMode::Date => "Set report date",
        _ => "Input",
    };
    let area = centered_rect(60, 20, frame.area());
    frame.render_widget(Clear, area);
    let input = Paragraph::new(app.input.as_str())
        .block(Block::default().title(title).borders(Borders::ALL))
        .style(Style::default().fg(Color::Yellow));
    frame.render_widget(input, area);
}

fn render_date_picker(frame: &mut Frame, app: &App) {
    let area = centered_rect(70, 70, frame.area());
    frame.render_widget(Clear, area);

    let text = Text::from(date_picker_lines(app));
    let picker = Paragraph::new(text)
        .block(
            Block::default()
                .title(format!("Reports calendar — {}", app.selected_repo()))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .style(Style::default().fg(Color::Gray).bg(Color::Black))
        .wrap(Wrap { trim: false });
    frame.render_widget(picker, area);
}

fn date_picker_lines(app: &App) -> Vec<Line<'static>> {
    let month_start =
        NaiveDate::from_ymd_opt(app.calendar_date.year(), app.calendar_date.month(), 1)
            .unwrap_or(app.calendar_date);
    let first_weekday = month_start.weekday().num_days_from_monday() as usize;
    let days = days_in_month(app.calendar_date.year(), app.calendar_date.month());

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!(
                    "{} {}",
                    app.calendar_date.format("%B"),
                    app.calendar_date.year()
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled("● generated/read report", Style::default().fg(Color::Green)),
        ]),
        Line::raw(""),
        Line::from(Span::styled(
            " Mo   Tu   We   Th   Fr   Sa   Su",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let mut day = 1u32;
    for week in 0..6 {
        let mut spans = Vec::new();
        for weekday in 0..7 {
            if (week == 0 && weekday < first_weekday) || day > days {
                spans.push(Span::raw("     "));
                continue;
            }
            let date =
                NaiveDate::from_ymd_opt(app.calendar_date.year(), app.calendar_date.month(), day)
                    .unwrap_or(app.calendar_date);
            let has_report = app.generated_report_dates.contains(&date);
            let is_selected = date == app.calendar_date;
            let is_current = date == app.date;
            let marker = if has_report { "●" } else { " " };
            let style = if is_selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else if is_current {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else if has_report {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::Gray)
            };
            spans.push(Span::styled(format!("{marker}{day:>2}  "), style));
            day += 1;
        }
        lines.push(Line::from(spans));
        if day > days {
            break;
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        Span::styled("Manual date: ", Style::default().fg(Color::Green)),
        Span::styled(
            app.input.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        "Enter apply · Esc cancel · arrows/j/k/h/l move day/week · PgUp/PgDn month",
        Style::default().fg(Color::DarkGray),
    )));
    lines
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    next.and_then(|date| date.checked_sub_days(Days::new(1)))
        .map(|date| date.day())
        .unwrap_or(30)
}

fn render_confirm_popup(frame: &mut Frame, app: &App) {
    let area = centered_rect(60, 20, frame.area());
    frame.render_widget(Clear, area);
    let text = format!(
        "Remove {}?\n\nPress y to confirm or n/Esc to cancel.",
        app.selected_repo()
    );
    let paragraph =
        Paragraph::new(text).block(Block::default().title("Confirm").borders(Borders::ALL));
    frame.render_widget(paragraph, area);
}

fn pr_list_item(app: &App, pr: &PullRequest) -> ListItem<'static> {
    let key = format!("{}#{}", app.selected_repo(), pr.number);
    let extras = app.extras.get(&key);
    let diff_summary = pr_diff_summary(extras);
    let comment_summary = pr_comment_summary(extras);

    ListItem::new(vec![
        Line::from(vec![
            Span::styled(
                format!("#{}", pr.number),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(pr.title.clone(), Style::default().fg(Color::White)),
        ]),
        Line::from(vec![
            Span::styled(format!("@{}", pr.author), Style::default().fg(Color::Green)),
            Span::raw("  "),
            Span::styled(diff_summary, Style::default().fg(Color::DarkGray)),
            Span::raw("  "),
            Span::styled(comment_summary, Style::default().fg(Color::Magenta)),
        ]),
    ])
}

fn pr_diff_summary(extras: Option<&PrExtras>) -> String {
    let Some(files) = extras.and_then(|extras| extras.files.as_ref()) else {
        return "+? -? files ?".to_string();
    };
    let additions: i64 = files.iter().map(|file| file.additions).sum();
    let deletions: i64 = files.iter().map(|file| file.deletions).sum();
    format!("+{additions} -{deletions} files {}", files.len())
}

fn pr_comment_summary(extras: Option<&PrExtras>) -> String {
    let Some(extras) = extras else {
        return "comments ?".to_string();
    };
    let pr_comments = extras
        .discussion
        .as_ref()
        .map(|discussion| discussion.comments.len() + discussion.reviews.len());
    let issue_comments = extras
        .linked_issue
        .as_ref()
        .and_then(|issue| issue.as_ref())
        .map(|issue| issue.comments.len());
    match (pr_comments, issue_comments) {
        (Some(pr_count), Some(issue_count)) => format!("comments {}", pr_count + issue_count),
        (Some(pr_count), None) => format!("comments {pr_count}+?"),
        (None, Some(issue_count)) => format!("comments {issue_count}+?"),
        (None, None) => "comments ?".to_string(),
    }
}

fn selected_review_context_text(app: &App) -> Text<'static> {
    match app.detail_tab {
        DetailTab::Issue => Text::from(selected_pr_issue_lines(app)),
        DetailTab::Summary => Text::from(selected_pr_summary_lines(app)),
        DetailTab::Files => Text::from(selected_pr_files_lines(app)),
        DetailTab::Diff | DetailTab::Discussion => Text::from(selected_pr_discussion_lines(app)),
        DetailTab::LlmReport => Text::from(selected_pr_llm_report_lines(app)),
    }
}

fn selected_pr_detail_text(app: &App) -> Text<'static> {
    match app.detail_tab {
        DetailTab::Summary => Text::from(selected_pr_summary_lines(app)),
        DetailTab::Files => Text::from(selected_pr_files_lines(app)),
        DetailTab::Diff => selected_pr_diff_text(app),
        DetailTab::Discussion => Text::from(selected_pr_discussion_lines(app)),
        DetailTab::Issue => Text::from(selected_pr_issue_lines(app)),
        DetailTab::LlmReport => Text::from(selected_pr_llm_report_lines(app)),
    }
}

fn selected_pr_llm_report_lines(app: &App) -> Vec<Line<'static>> {
    let Some(pr) = app.selected_pr() else {
        return vec![Line::from(Span::styled(
            "No PR selected.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let Some(report) = app
        .selected_extra()
        .and_then(|extras| extras.llm_report.as_ref())
    else {
        let headline = if app.loading {
            format!("Generating LLM report for #{}…", pr.number)
        } else {
            format!("No LLM report generated for #{} yet.", pr.number)
        };
        let headline_style = if app.loading {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        return vec![
            Line::from(Span::styled(headline, headline_style)),
            Line::raw(""),
            Line::from(Span::styled(
                "Press Shift-L to generate a contextual PR impact report.",
                Style::default().fg(Color::Yellow),
            )),
            Line::raw(""),
            Line::from(Span::styled(
                format!(
                    "Provider: {} · model: {} · key env: {}",
                    app.config.llm.provider, app.config.llm.model, app.config.llm.api_key_env
                ),
                Style::default().fg(Color::DarkGray),
            )),
        ];
    };

    let mut lines = vec![
        Line::from(Span::styled(
            report.headline.clone(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            report.one_sentence_summary.clone(),
            Style::default().fg(Color::White),
        )),
        Line::raw(""),
        metadata_line("Subsystems", &report.subsystems.join(", ")),
        metadata_line("Change kind", &report.change_kind),
        metadata_line("User visible", &report.user_visible.classification),
        Line::from(Span::styled(
            report.user_visible.explanation.clone(),
            Style::default().fg(Color::Gray),
        )),
        metadata_line("Confidence", &report.confidence),
        metadata_line("Model", &report.model),
        Line::raw(""),
    ];

    push_section(&mut lines, "Database context");
    for item in &report.database_context {
        lines.push(Line::from(vec![
            Span::styled("• ", Style::default().fg(Color::Blue)),
            Span::styled(
                item.concept.clone(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            item.explanation.clone(),
            Style::default().fg(Color::Gray),
        )));
        lines.push(Line::from(Span::styled(
            format!("Relation: {}", item.relation_to_pr),
            Style::default().fg(Color::DarkGray),
        )));
    }

    push_section(&mut lines, "Impact");
    lines.push(metadata_line("Correctness", &report.impact.correctness));
    lines.push(metadata_line("Performance", &report.impact.performance));
    lines.push(metadata_line("Compatibility", &report.impact.compatibility));
    lines.push(metadata_line(
        "Maintainability",
        &report.impact.maintainability,
    ));

    push_bullets(&mut lines, "Downstream effects", &report.downstream_effects);
    push_bullets(&mut lines, "Review focus", &report.review_focus);

    push_section(&mut lines, "Notable files");
    for file in &report.notable_files {
        lines.push(Line::from(vec![
            Span::styled("• ", Style::default().fg(Color::Blue)),
            Span::styled(file.path.clone(), Style::default().fg(Color::White)),
            Span::styled(
                format!(" — {}", file.why_it_matters),
                Style::default().fg(Color::Gray),
            ),
        ]));
    }

    push_bullets(&mut lines, "Missing evidence", &report.missing_evidence);
    lines
}

fn push_section(lines: &mut Vec<Line<'static>>, title: &str) {
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));
}

fn push_bullets(lines: &mut Vec<Line<'static>>, title: &str, bullets: &[String]) {
    push_section(lines, title);
    if bullets.is_empty() {
        lines.push(Line::from(Span::styled(
            "None stated.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    for bullet in bullets {
        lines.push(Line::from(vec![
            Span::styled("• ", Style::default().fg(Color::Blue)),
            Span::styled(bullet.clone(), Style::default().fg(Color::Gray)),
        ]));
    }
}

fn selected_pr_summary_lines(app: &App) -> Vec<Line<'static>> {
    let Some(pr) = app.selected_pr() else {
        return vec![Line::from(vec![Span::styled(
            "No PR selected. Generate a report, then select a PR from the list.",
            Style::default().fg(Color::DarkGray),
        )])];
    };

    let labels = if pr.labels.is_empty() {
        "none".to_string()
    } else {
        pr.labels.join(", ")
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!("#{}", pr.number),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                pr.title.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::raw(""),
        metadata_line("Author", &format!("@{}", pr.author)),
        metadata_line("Merged/closed", &pr.closed_at),
        metadata_line("Labels", &labels),
        metadata_line("URL", &pr.url),
        Line::raw(""),
        Line::from(Span::styled(
            "Body",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::raw(""),
    ];

    let body = clean_body(&pr.body);
    if body.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            "No PR body was provided.",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for line in styled_body_lines(&body) {
            lines.push(line);
        }
    }
    lines
}

fn comment_line_offset(app: &App, selected_index: usize) -> usize {
    match app.detail_tab {
        DetailTab::Discussion => discussion_comment_line_offset(app, selected_index),
        DetailTab::Issue => issue_comment_line_offset(app, selected_index),
        _ => 0,
    }
}

fn discussion_comment_line_offset(app: &App, selected_index: usize) -> usize {
    let Some(discussion) = app
        .selected_extra()
        .and_then(|extras| extras.discussion.as_ref())
    else {
        return 0;
    };
    let mut line = 1;
    if !discussion.comments.is_empty() {
        line += 2;
        for idx in 0..discussion.comments.len() {
            if idx == selected_index {
                return line;
            }
            line += rendered_comment_line_count(app, idx, &discussion.comments[idx].body);
        }
    }
    if !discussion.reviews.is_empty() {
        line += 2;
        for review_idx in 0..discussion.reviews.len() {
            let idx = discussion.comments.len() + review_idx;
            if idx == selected_index {
                return line;
            }
            line += rendered_comment_line_count(app, idx, &discussion.reviews[review_idx].body);
        }
    }
    0
}

fn issue_comment_line_offset(app: &App, selected_index: usize) -> usize {
    let Some(issue) = app
        .selected_extra()
        .and_then(|extras| extras.linked_issue.as_ref())
        .and_then(|issue| issue.as_ref())
    else {
        return 0;
    };
    let mut line = 10 + styled_body_lines(&clean_body(&issue.body)).len();
    if !issue.comments.is_empty() {
        line += 2;
        for idx in 0..issue.comments.len() {
            if idx == selected_index {
                return line;
            }
            line += rendered_comment_line_count(app, idx, &issue.comments[idx].body);
        }
    }
    0
}

fn rendered_comment_line_count(app: &App, idx: usize, body: &str) -> usize {
    if app.is_comment_collapsed(idx) {
        3
    } else {
        2 + styled_body_lines(&clean_body(body)).len()
    }
}

fn selected_pr_discussion_lines(app: &App) -> Vec<Line<'static>> {
    let Some(extras) = app.selected_extra() else {
        return vec![Line::from(Span::styled(
            "Discussion is not loaded yet. Switch away and back to retry.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let Some(discussion) = &extras.discussion else {
        return vec![Line::from(Span::styled(
            "Discussion is not loaded yet.",
            Style::default().fg(Color::DarkGray),
        ))];
    };

    let mut lines = vec![Line::from(Span::styled(
        format!(
            "{} comments, {} reviews",
            discussion.comments.len(),
            discussion.reviews.len()
        ),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ))];

    if !discussion.comments.is_empty() {
        lines.push(Line::raw(""));
        lines.push(section_heading("Comments"));
        for (idx, comment) in discussion.comments.iter().enumerate() {
            push_comment_lines(
                &mut lines,
                &comment.author,
                comment.created_at.as_deref(),
                &comment.body,
                idx == app.selected_comment,
                app.is_comment_collapsed(idx),
            );
        }
    }

    if !discussion.reviews.is_empty() {
        lines.push(Line::raw(""));
        lines.push(section_heading("Reviews"));
        for (review_idx, review) in discussion.reviews.iter().enumerate() {
            let idx = discussion.comments.len() + review_idx;
            let when = review.submitted_at.as_deref();
            push_comment_lines(
                &mut lines,
                &format!("{} ({})", review.author, review.state),
                when,
                &review.body,
                idx == app.selected_comment,
                app.is_comment_collapsed(idx),
            );
        }
    }

    if discussion.comments.is_empty() && discussion.reviews.is_empty() {
        lines.push(Line::from(Span::styled(
            "No PR discussion was returned by GitHub.",
            Style::default().fg(Color::DarkGray),
        )));
    }

    lines
}

fn selected_pr_issue_lines(app: &App) -> Vec<Line<'static>> {
    let Some(extras) = app.selected_extra() else {
        return vec![Line::from(Span::styled(
            "Issue context is not loaded yet. Switch away and back to retry.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let Some(linked_issue) = &extras.linked_issue else {
        return vec![Line::from(Span::styled(
            "Issue context is not loaded yet.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let Some(issue) = linked_issue else {
        return vec![Line::from(Span::styled(
            "No linked issue found in the PR title/body.",
            Style::default().fg(Color::DarkGray),
        ))];
    };

    let labels = if issue.labels.is_empty() {
        "none".to_string()
    } else {
        issue.labels.join(", ")
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!("{}#{}", issue.repo, issue.number),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                issue.title.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::raw(""),
        metadata_line("State", &issue.state),
        metadata_line("Author", &format!("@{}", issue.author)),
        metadata_line("Labels", &labels),
        metadata_line("URL", &issue.url),
        Line::raw(""),
        section_heading("Issue body"),
    ];

    lines.extend(styled_body_lines(&clean_body(&issue.body)));

    if !issue.comments.is_empty() {
        lines.push(Line::raw(""));
        lines.push(section_heading("Issue comments"));
        for (idx, comment) in issue.comments.iter().enumerate() {
            push_comment_lines(
                &mut lines,
                &comment.author,
                comment.created_at.as_deref(),
                &comment.body,
                idx == app.selected_comment,
                app.is_comment_collapsed(idx),
            );
        }
    }

    lines
}

fn section_heading(title: &str) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    ))
}

fn push_comment_lines(
    lines: &mut Vec<Line<'static>>,
    author: &str,
    when: Option<&str>,
    body: &str,
    selected: bool,
    collapsed: bool,
) {
    lines.push(Line::raw(""));
    let marker = if selected { "▸ " } else { "  " };
    let author_style = if selected {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    };
    lines.push(Line::from(vec![
        Span::styled(marker, Style::default().fg(Color::Blue)),
        Span::styled(format!("@{author}"), author_style),
        Span::raw("  "),
        Span::styled(
            when.unwrap_or("").to_string(),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            if collapsed {
                "  [collapsed]"
            } else {
                "  [c collapse]"
            },
            Style::default().fg(Color::DarkGray),
        ),
    ]));
    if collapsed {
        let preview = clean_body(body)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("empty comment")
            .chars()
            .take(100)
            .collect::<String>();
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(preview, Style::default().fg(Color::DarkGray)),
        ]));
    } else {
        lines.extend(styled_body_lines(&clean_body(body)));
    }
}

fn selected_pr_files_lines(app: &App) -> Vec<Line<'static>> {
    let Some(pr) = app.selected_pr() else {
        return vec![Line::from(Span::styled(
            "No PR selected.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let Some(extras) = app.selected_extra() else {
        return vec![Line::from(Span::styled(
            "Files are not loaded yet. Press Tab away and back, or reselect the PR.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let Some(files) = &extras.files else {
        return vec![Line::from(Span::styled(
            "Files are not loaded yet.",
            Style::default().fg(Color::DarkGray),
        ))];
    };

    let visible_files = app.visible_files();
    let hidden_count = files.len().saturating_sub(visible_files.len());
    let additions: i64 = visible_files.iter().map(|file| file.additions).sum();
    let deletions: i64 = visible_files.iter().map(|file| file.deletions).sum();
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!("#{}", pr.number),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" changed files"),
        ]),
        Line::from(vec![
            Span::styled(
                format!("{} files", visible_files.len()),
                Style::default().fg(Color::White),
            ),
            Span::styled(
                format!("  {hidden_count} hidden by filter"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw("  "),
            Span::styled(format!("+{additions}"), Style::default().fg(Color::Green)),
            Span::raw("  "),
            Span::styled(format!("-{deletions}"), Style::default().fg(Color::Red)),
        ]),
        Line::raw(""),
    ];

    if visible_files.is_empty() {
        lines.push(Line::from(Span::styled(
            "No files match the active filter. Edit ignored_file_patterns in config.json to change this.",
            Style::default().fg(Color::DarkGray),
        )));
        return lines;
    }

    for (idx, file) in visible_files.iter().enumerate() {
        let selected = idx == app.selected_file;
        let marker = if selected { "▸ " } else { "  " };
        let path_style = if selected {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(vec![
            Span::styled(marker, Style::default().fg(Color::Blue)),
            Span::styled(
                format!("+{:<5}", file.additions),
                Style::default().fg(Color::Green),
            ),
            Span::styled(
                format!("-{:<5}", file.deletions),
                Style::default().fg(Color::Red),
            ),
            Span::styled(file.path.clone(), path_style),
        ]));
    }
    lines
}

fn selected_pr_diff_text(app: &App) -> Text<'static> {
    let Some(extras) = app.selected_extra() else {
        return Text::from(Line::from(Span::styled(
            "Diff is not loaded yet. Press Tab away and back, or reselect the PR.",
            Style::default().fg(Color::DarkGray),
        )));
    };
    let Some(diff) = &extras.diff else {
        return Text::from(Line::from(Span::styled(
            "Diff is not loaded yet.",
            Style::default().fg(Color::DarkGray),
        )));
    };
    let visible_paths = app.visible_file_paths();
    Text::from(render_diff_lines(
        diff,
        app.selected_file_path(),
        &visible_paths,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffLineKind {
    FileHeader,
    FileMeta,
    Hunk,
    Add,
    Delete,
    Context,
    Meta,
}

fn render_diff_lines(
    diff: &str,
    selected_path: Option<&str>,
    visible_paths: &[String],
) -> Vec<Line<'static>> {
    if visible_paths.is_empty() {
        return vec![Line::from(Span::styled(
            "No changed files match the active filter.",
            Style::default().fg(Color::DarkGray),
        ))];
    }

    let mut lines = Vec::new();
    let cleaned = strip_terminal_controls(diff);
    let mut truncated = false;
    let mut active_file_matches = false;

    for (idx, raw_line) in cleaned.lines().enumerate() {
        if idx >= MAX_DIFF_LINES {
            truncated = true;
            break;
        }
        let line = raw_line.trim_end_matches('\r');
        if let Some(path) = diff_file_path(line) {
            let visible = visible_paths
                .iter()
                .any(|visible_path| visible_path == &path);
            active_file_matches = visible
                && selected_path
                    .map(|selected| selected == path)
                    .unwrap_or(true);
            if active_file_matches {
                if !lines.is_empty() {
                    lines.push(Line::raw(""));
                }
                lines.push(diff_file_separator(&path));
            }
            continue;
        }
        if active_file_matches {
            lines.push(styled_diff_line(
                lines.len() + 1,
                classify_diff_line(line),
                line,
            ));
        }
    }

    if truncated {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            format!(
                "Diff truncated after {MAX_DIFF_LINES} lines. Use `gh pr diff` externally for the full diff."
            ),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No diff was returned for the selected file/PR.",
            Style::default().fg(Color::DarkGray),
        )));
    }

    lines
}

fn diff_file_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    let mut parts = rest.split_whitespace();
    let _old = parts.next()?;
    let new = parts.next()?;
    Some(new.trim_start_matches("b/").to_string())
}

fn diff_file_separator(path: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled("──── ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            path.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ", Style::default().fg(Color::DarkGray)),
        Span::styled("─".repeat(32), Style::default().fg(Color::DarkGray)),
    ])
}

fn classify_diff_line(line: &str) -> DiffLineKind {
    if line.starts_with("@@") {
        DiffLineKind::Hunk
    } else if line.starts_with("+++") || line.starts_with("---") {
        DiffLineKind::FileMeta
    } else if line.starts_with('+') {
        DiffLineKind::Add
    } else if line.starts_with('-') {
        DiffLineKind::Delete
    } else if line.starts_with(' ') {
        DiffLineKind::Context
    } else if line.starts_with("index ")
        || line.starts_with("new file mode")
        || line.starts_with("deleted file mode")
        || line.starts_with("similarity index")
        || line.starts_with("rename from")
        || line.starts_with("rename to")
    {
        DiffLineKind::FileMeta
    } else if line.starts_with("diff --git") {
        DiffLineKind::FileHeader
    } else {
        DiffLineKind::Meta
    }
}

fn styled_diff_line(display_no: usize, kind: DiffLineKind, line: &str) -> Line<'static> {
    let (prefix, style) = match kind {
        DiffLineKind::FileHeader => (
            "file",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        DiffLineKind::FileMeta => ("meta", Style::default().fg(Color::DarkGray)),
        DiffLineKind::Hunk => (
            "hunk",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        DiffLineKind::Add => (" +  ", Style::default().fg(Color::Green)),
        DiffLineKind::Delete => (" -  ", Style::default().fg(Color::Red)),
        DiffLineKind::Context => ("    ", Style::default().fg(Color::Gray)),
        DiffLineKind::Meta => ("    ", Style::default().fg(Color::DarkGray)),
    };

    Line::from(vec![
        Span::styled(
            format!("{:>4} │ ", display_no),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("{prefix:<4} │ "),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(line.to_string(), style),
    ])
}

fn strip_terminal_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if ch == '\t' {
            out.push_str("    ");
        } else if ch == '\n' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn metadata_line(key: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{key:<14}"),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(value.to_string(), Style::default().fg(Color::White)),
    ])
}

fn styled_body_lines(body: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut in_code_block = false;
    let mut code_language = String::new();
    let mut code_lines = Vec::new();

    for line in body.lines() {
        if let Some(language) = fenced_code_language(line) {
            if in_code_block {
                lines.extend(highlight_code_block(&code_language, &code_lines));
                code_lines.clear();
                code_language.clear();
                in_code_block = false;
            } else {
                in_code_block = true;
                code_language = language;
            }
            lines.push(code_fence_line(line));
            continue;
        }

        if in_code_block {
            code_lines.push(line.to_string());
        } else {
            lines.push(styled_body_line(line));
        }
    }

    if in_code_block {
        lines.extend(highlight_code_block(&code_language, &code_lines));
    }

    lines
}

fn styled_body_line(line: &str) -> Line<'static> {
    let mut spans = Vec::new();

    if let Some(title) = line.strip_prefix("# ") {
        spans.push(Span::styled(
            title.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    } else if let Some(title) = line.strip_prefix("## ") {
        spans.push(Span::styled(
            title.to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    } else if let Some(title) = line.strip_prefix("### ") {
        spans.push(Span::styled(
            title.to_string(),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    } else if let Some(item) = line.strip_prefix("- ") {
        spans.push(Span::styled("• ", Style::default().fg(Color::Blue)));
        push_styled_report_text(&mut spans, item);
    } else if line.trim().is_empty() {
        spans.push(Span::raw(""));
    } else {
        push_styled_report_text(&mut spans, line);
    }

    Line::from(spans)
}

fn fenced_code_language(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("```")?;
    Some(
        rest.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string(),
    )
}

fn code_fence_line(line: &str) -> Line<'static> {
    Line::from(Span::styled(
        line.to_string(),
        Style::default().fg(Color::DarkGray),
    ))
}

fn highlight_code_block(language: &str, code_lines: &[String]) -> Vec<Line<'static>> {
    let syntax_set = syntax_set();
    let syntax = syntax_set
        .find_syntax_by_token(language)
        .or_else(|| syntax_set.find_syntax_by_extension(language))
        .unwrap_or_else(|| syntax_set.find_syntax_plain_text());
    let mut highlighter = HighlightLines::new(syntax, syntax_theme());

    code_lines
        .iter()
        .map(|line| match highlighter.highlight_line(line, syntax_set) {
            Ok(ranges) => Line::from(
                ranges
                    .into_iter()
                    .map(|(style, text)| Span::styled(text.to_string(), syntect_style(style)))
                    .collect::<Vec<_>>(),
            ),
            Err(_) => Line::from(Span::styled(line.clone(), Style::default().fg(Color::Gray))),
        })
        .collect()
}

fn syntax_set() -> &'static SyntaxSet {
    static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn syntax_theme() -> &'static Theme {
    static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();
    let theme_set = THEME_SET.get_or_init(ThemeSet::load_defaults);
    theme_set
        .themes
        .get("base16-ocean.dark")
        .or_else(|| theme_set.themes.values().next())
        .expect("syntect default themes should not be empty")
}

fn syntect_style(style: SyntectStyle) -> Style {
    Style::default().fg(Color::Rgb(
        style.foreground.r,
        style.foreground.g,
        style.foreground.b,
    ))
}

fn push_styled_report_text(spans: &mut Vec<Span<'static>>, text: &str) {
    if let Some((key, value)) = text.split_once(':') {
        if matches!(key, "Author" | "Merged/closed" | "Labels" | "URL") {
            spans.push(Span::styled(
                format!("{key}:"),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
            if key == "URL" {
                spans.push(Span::styled(
                    value.trim().to_string(),
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::UNDERLINED),
                ));
            } else {
                spans.push(Span::styled(
                    value.trim().to_string(),
                    Style::default().fg(Color::White),
                ));
            }
            return;
        }
    }

    let mut remaining = text;
    while let Some(start) = remaining.find('`') {
        let (before, after_start) = remaining.split_at(start);
        if !before.is_empty() {
            spans.push(Span::styled(
                before.to_string(),
                Style::default().fg(Color::Gray),
            ));
        }
        let after_start = &after_start[1..];
        if let Some(end) = after_start.find('`') {
            let (code, after_end) = after_start.split_at(end);
            spans.push(Span::styled(
                code.to_string(),
                Style::default()
                    .fg(Color::Yellow)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ));
            remaining = &after_end[1..];
        } else {
            spans.push(Span::styled(
                "`".to_string(),
                Style::default().fg(Color::Gray),
            ));
            remaining = after_start;
            break;
        }
    }
    if !remaining.is_empty() {
        spans.push(Span::styled(
            remaining.to_string(),
            Style::default().fg(Color::Gray),
        ));
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_repo_slugs() {
        assert!(is_repo_slug("duckdb/duckdb"));
        assert!(!is_repo_slug("duckdb"));
        assert!(!is_repo_slug("duckdb/duckdb/extra"));
    }

    #[test]
    fn renders_empty_report() {
        let date = NaiveDate::from_ymd_opt(2026, 7, 2).unwrap();
        let report = render_markdown_report("duckdb/duckdb", date, &[]);
        assert!(report.contains("Merged PRs: 0"));
    }

    #[test]
    fn matches_default_ignored_file_patterns() {
        assert!(file_pattern_matches("*.test", "src/foo.test"));
        assert!(file_pattern_matches("*.test.*", "src/foo.test.ts"));
        assert!(file_pattern_matches("test/**", "test/foo.rs"));
        assert!(file_pattern_matches("**/test/**", "src/test/foo.rs"));
        assert!(!file_pattern_matches("*.test.*", "src/foo.rs"));
    }

    #[test]
    fn finds_linked_issues() {
        let linked = find_linked_issue("duckdb/duckdb", 23555, "", "Fixes #123").unwrap();
        assert_eq!(linked.repo, "duckdb/duckdb");
        assert_eq!(linked.number, 123);

        let linked = find_linked_issue(
            "duckdb/duckdb",
            23555,
            "",
            "Closes other/repo#456 and adds tests",
        )
        .unwrap();
        assert_eq!(linked.repo, "other/repo");
        assert_eq!(linked.number, 456);

        assert!(find_linked_issue("duckdb/duckdb", 23555, "", "See #23555").is_none());
    }
}
