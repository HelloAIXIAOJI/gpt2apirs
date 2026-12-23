//! 图片页：浏览在线图片（第三方查看器）与归档清理两个标签页。

use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use gpt2apirs_storage::repo::{
    ImageArchiveRepo, ImageAssetQuery, ImageAssetRepo, ImageAssetRow, ImageArchiveRow,
};
use serde::Deserialize;

use super::accounts::encode;
use super::has_session;
use super::nav;
use crate::state::AppState;

/// 一页里的图片。
pub struct ImageCard {
    url: String,
    thumb: String,
    title: String,
    meta: String,
}

impl ImageCard {
    fn from_row(row: &ImageAssetRow, base: &str) -> Self {
        let title = row.prompt.clone().unwrap_or_else(|| "（无提示词）".to_string());
        Self {
            url: format!("{base}/{}", row.rel_path),
            // 网格用缩略图，灯箱打开原图。
            thumb: format!(
                "{base}/image-thumbnails/{}",
                row.rel_path.trim_start_matches("images/")
            ),
            title: title.chars().take(80).collect(),
            meta: format!(
                "{} · {}",
                row.created_at.format("%Y-%m-%d %H:%M"),
                format_bytes(row.bytes.max(0) as u64)
            ),
        }
    }
}

/// 归档记录的一行。
pub struct ArchiveRow {
    file_name: String,
    images: String,
    image_bytes: String,
    archive_bytes: String,
    created_at: String,
}

impl ArchiveRow {
    fn from_row(row: &ImageArchiveRow) -> Self {
        Self {
            file_name: row.file_name.clone(),
            images: row.image_count.to_string(),
            image_bytes: format_bytes(row.image_bytes.max(0) as u64),
            archive_bytes: format_bytes(row.bytes.max(0) as u64),
            created_at: row.created_at.format("%Y-%m-%d %H:%M").to_string(),
        }
    }
}

/// 标签页与分页参数。
#[derive(Debug, Default, Deserialize)]
pub struct PanelQuery {
    /// `browse` 或 `archive`。
    #[serde(default)]
    pub tab: Option<String>,
    /// 页码，从 1 开始。
    #[serde(default)]
    pub page: Option<i64>,
    /// 提示条。
    #[serde(default)]
    pub flash: Option<String>,
    /// 提示词关键词（子串匹配，大小写不敏感）。
    #[serde(default)]
    pub keyword: Option<String>,
    /// 只看某个账号。
    #[serde(default)]
    pub account: Option<uuid::Uuid>,
    /// 只看最近 N 天（0/空 = 不限）。
    #[serde(default)]
    pub days: Option<i64>,
}

/// 当前生效的筛选条件。
///
/// 单独拎出来是因为它要同时喂给三处：查询、汇总、以及**所有链接**。
/// 链接里漏一个条件，翻页就悄悄把筛选丢了 —— 桶那次就是这么错的。
#[derive(Debug, Clone, Default)]
struct ActiveFilters {
    keyword: String,
    account: String,
    days: i64,
}

impl ActiveFilters {
    fn from_query(query: &PanelQuery) -> Self {
        Self {
            keyword: query
                .keyword
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .to_string(),
            account: query
                .account
                .map(|id| id.to_string())
                .unwrap_or_default(),
            days: query.days.unwrap_or(0).max(0),
        }
    }

    /// 拼在链接后面的部分（已 URL 编码）。
    fn suffix(&self) -> String {
        let mut out = String::new();
        if !self.keyword.is_empty() {
            out.push_str(&format!("&keyword={}", encode(&self.keyword)));
        }
        if !self.account.is_empty() {
            out.push_str(&format!("&account={}", encode(&self.account)));
        }
        if self.days > 0 {
            out.push_str(&format!("&days={}", self.days));
        }
        out
    }

    fn since(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        (self.days > 0).then(|| chrono::Utc::now() - chrono::Duration::days(self.days))
    }
}

/// 账号下拉项。
pub struct AccountOption {
    /// 账号 id。
    pub id: String,
    /// 显示名。
    pub label: String,
    /// 是否选中。
    pub selected: bool,
}

/// 页面数据（整页与局部共用）。
struct PanelData {
    tab: String,
    count: String,
    bytes: String,
    error: String,
    images: Vec<ImageCard>,
    page: i64,
    pages: i64,
    prev_href: String,
    next_href: String,
    has_prev: bool,
    has_next: bool,
    archives: Vec<ArchiveRow>,
    tab_browse_href: String,
    tab_archive_href: String,
    /// 局部刷新用的分页地址（htmx 走 `/gallery/panel`），同样带筛选。
    prev_panel_href: String,
    next_panel_href: String,
    /// 局部刷新用的标签页地址。
    tab_browse_panel_href: String,
    tab_archive_panel_href: String,
    /// 筛选表单的当前值（回填用）。
    keyword: String,
    /// 天数选项。
    days: i64,
    /// 账号下拉。
    accounts: Vec<AccountOption>,
    /// 没有筛选时的「清空」链接。
    clear_href: String,
    /// 有没有生效中的筛选（决定要不要显示清空/「共 N 张」的措辞）。
    filtered: bool,
}

/// 整页。
#[derive(Template)]
#[template(path = "gallery.html")]
struct GalleryPage {
    nav: Vec<nav::NavItem>,
    flash: String,
    data: PanelData,
}

/// 局部面板（htmx 换页用）。
#[derive(Template)]
#[template(path = "gallery_panel.html")]
struct GalleryPanel {
    data: PanelData,
}

/// `GET /gallery`
pub async fn index(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PanelQuery>,
) -> Response {
    if !has_session(&state, &headers) {
        return Redirect::to("/").into_response();
    }
    let data = load(&state, &query).await;
    let flash = query.flash.clone().unwrap_or_default();
    render(GalleryPage {
        nav: nav::items("/gallery"),
        flash,
        data,
    })
}

/// `GET /images/download` —— 把在线图片打包成 tar.gz 流式下载。
pub async fn download_all(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !has_session(&state, &headers) {
        return Redirect::to("/").into_response();
    }
    let repo = ImageAssetRepo::new(state.db.clone());
    // 仓储单次最多 200 条，这里分页取全量，别把大库静默截断。
    let mut rows = Vec::new();
    let mut offset = 0i64;
    loop {
        match repo
            .list(&ImageAssetQuery {
                account_id: None,
                since: None,
                keyword: None,
                limit: 200,
                offset,
            })
            .await
        {
            Ok(batch) => {
                let count = batch.len() as i64;
                rows.extend(batch);
                if count < 200 {
                    break;
                }
                offset += 200;
            }
            Err(error) => {
                tracing::warn!(%error, "读取图片列表失败");
                break;
            }
        }
    }
    let Ok(root) = gpt2apirs_core::paths::data_dir() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "定位数据目录失败").into_response();
    };
    let items: Vec<(String, std::path::PathBuf)> = rows
        .iter()
        .map(|row| {
            let absolute = root.join(row.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            (row.rel_path.clone(), absolute)
        })
        .collect();
    let file_name = format!(
        "images-{}.tar.gz",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    );
    crate::images_download::tar_gz_stream(file_name, items)
}

/// `GET /gallery/panel` —— 只回面板内容，供标签与翻页局部刷新。
pub async fn panel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PanelQuery>,
) -> Response {
    if !has_session(&state, &headers) {
        return Redirect::to("/").into_response();
    }
    let data = load(&state, &query).await;
    render(GalleryPanel { data })
}

async fn load(state: &Arc<AppState>, query: &PanelQuery) -> PanelData {
    let tab = match query.tab.as_deref() {
        Some("archive") => "archive".to_string(),
        _ => "browse".to_string(),
    };
    let page = query.page.unwrap_or(1).max(1);
    let repo = ImageAssetRepo::new(state.db.clone());
    let mut error = String::new();
    let filters = ActiveFilters::from_query(query);
    let account_id = filters.account.parse::<uuid::Uuid>().ok();
    let since = filters.since();
    let keyword = (!filters.keyword.is_empty()).then(|| filters.keyword.clone());
    // 汇总与列表用同一组条件：筛了关键词却显示全库张数，等于骗人
    let (count, bytes, total) = match repo
        .stats_matching(&ImageAssetQuery {
            account_id,
            since,
            keyword: keyword.clone(),
            limit: 1,
            offset: 0,
        })
        .await
    {
        Ok(stats) => (
            stats.count.to_string(),
            format_bytes(stats.bytes.max(0) as u64),
            stats.count,
        ),
        Err(failure) => {
            error = format!("读取失败（{failure}）");
            ("-".to_string(), "-".to_string(), 0)
        }
    };
    let size = super::pagination::page_size(&state.settings);
    let pages = ((total + size - 1) / size).max(1);
    let page = page.min(pages);

    let images = if tab == "browse" {
        match repo
            .list(&ImageAssetQuery {
                account_id,
                since,
                keyword: keyword.clone(),
                limit: size,
                offset: (page - 1) * size,
            })
            .await
        {
            Ok(rows) => rows
                .iter()
                .map(|row| ImageCard::from_row(row, ""))
                .collect(),
            Err(failure) => {
                if error.is_empty() {
                    error = format!("读取图片列表失败（{failure}）");
                }
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let archives = if tab == "archive" {
        ImageArchiveRepo::new(state.db.clone())
            .list(20)
            .await
            .map(|rows| rows.iter().map(ArchiveRow::from_row).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // 所有链接都带上当前筛选：漏一个，翻页就悄悄把筛选丢了
    let suffix = filters.suffix();
    let accounts = crate::library::selectable_accounts(state)
        .await
        .into_iter()
        .map(|(id, label)| AccountOption {
            id: id.to_string(),
            label,
            selected: Some(id) == account_id,
        })
        .collect();
    let filtered = !filters.keyword.is_empty() || account_id.is_some() || filters.days > 0;

    PanelData {
        tab: tab.clone(),
        count,
        bytes,
        error,
        images,
        page,
        pages,
        prev_href: format!("/gallery?tab={tab}&page={}{suffix}", (page - 1).max(1)),
        next_href: format!("/gallery?tab={tab}&page={}{suffix}", (page + 1).min(pages)),
        has_prev: page > 1,
        has_next: page < pages,
        archives,
        tab_browse_href: format!("/gallery?tab=browse{suffix}"),
        tab_archive_href: format!("/gallery?tab=archive{suffix}"),
        prev_panel_href: format!("/gallery/panel?tab={tab}&page={}{suffix}", (page - 1).max(1)),
        next_panel_href: format!("/gallery/panel?tab={tab}&page={}{suffix}", (page + 1).min(pages)),
        tab_browse_panel_href: format!("/gallery/panel?tab=browse{suffix}"),
        tab_archive_panel_href: format!("/gallery/panel?tab=archive{suffix}"),
        keyword: filters.keyword.clone(),
        days: filters.days,
        accounts,
        clear_href: "/gallery?tab=browse".to_string(),
        filtered,
    }
}

/// 页面上的一次归档动作。
#[derive(Debug, Deserialize)]
pub struct ArchiveForm {
    /// `dry` 表示只预演。
    #[serde(default)]
    pub mode: String,
}

/// `POST /gallery/archive`
pub async fn archive(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<ArchiveForm>,
) -> Response {
    if !has_session(&state, &headers) {
        return Redirect::to("/").into_response();
    }
    let dry_run = form.mode == "dry";
    let message = match crate::image_archive::run(&state, dry_run).await {
        Ok(outcome) if outcome.dry_run => format!(
            "预演：将归档 {} 张（{}），包名 {}；未做任何删除",
            outcome.image_count,
            format_bytes(outcome.image_bytes),
            outcome.file_name
        ),
        Ok(outcome) => format!(
            "已归档 {} 张（原图 {}）→ {}（{}）",
            outcome.image_count,
            format_bytes(outcome.image_bytes),
            outcome.file_name,
            format_bytes(outcome.bytes)
        ),
        Err(error) => format!("归档失败：{error}"),
    };
    Redirect::to(&format!(
        "/gallery?tab=archive&flash={}",
        encode(&message)
    ))
    .into_response()
}

/// `POST /gallery/gc`：清理没有任何记录引用的参考图文件。
pub async fn gc(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !has_session(&state, &headers) {
        return Redirect::to("/").into_response();
    }
    let message = match crate::references::collect_garbage(&state).await {
        Ok(removed) => format!("已清理 {removed} 个无引用的参考图文件"),
        Err(error) => format!("清理失败：{error}"),
    };
    Redirect::to(&format!(
        "/gallery?tab=archive&flash={}",
        encode(&message)
    ))
    .into_response()
}

/// `POST /api/images/archive`（管理面 JSON 版）
pub async fn archive_api(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ArchiveQuery>,
) -> Result<axum::Json<serde_json::Value>, crate::error::ApiError> {
    let outcome = crate::image_archive::run(&state, query.dry_run)
        .await
        .map_err(|error| {
            crate::error::ApiError::admin(gpt2apirs_core::AppError::Internal(anyhow::anyhow!(
                "{error}"
            )))
        })?;
    Ok(axum::Json(serde_json::json!({
        "dry_run": outcome.dry_run,
        "file_name": outcome.file_name,
        "bytes": outcome.bytes,
        "image_count": outcome.image_count,
        "image_bytes": outcome.image_bytes,
    })))
}

/// 归档接口的查询参数。
#[derive(Debug, Deserialize)]
pub struct ArchiveQuery {
    /// 只预演不删除。
    #[serde(default)]
    pub dry_run: bool,
}

fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.1} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

fn render<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("模板渲染失败：{error}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 链接必须带上当前筛选。
    ///
    /// 这条盯的是「翻页/切标签把筛选悄悄丢掉」那一类 bug：
    /// 桶那次就是链接里漏了 bucket，点一下批量操作就跳回总览。
    #[test]
    fn suffix_carries_every_active_filter() {
        let filters = ActiveFilters {
            keyword: "橘猫".to_string(),
            account: "11111111-1111-1111-1111-111111111111".to_string(),
            days: 7,
        };
        let suffix = filters.suffix();
        assert!(suffix.contains("keyword="), "关键词要进链接：{suffix}");
        assert!(suffix.contains("account="), "账号要进链接：{suffix}");
        assert!(suffix.contains("days=7"), "天数要进链接：{suffix}");
        // 中文必须被编码，否则拼进 URL 就是坏链接
        assert!(!suffix.contains('猫'), "中文应被百分号编码：{suffix}");
    }

    /// 模板真的把筛选渲染出来了（表单值回填、链接带参数、文案变化）。
    ///
    /// 模板是编译期检查字段名的，但「值有没有回填」「切换后链接带不带」
    /// 这些只有渲染出来才看得见。
    #[test]
    fn panel_renders_filter_form_and_keeps_it_in_links() {
        let data = PanelData {
            tab: "browse".to_string(),
            count: "1".to_string(),
            bytes: "12 KB".to_string(),
            error: String::new(),
            // 分页块只在「有图片」时渲染，所以要放一张，否则测不到链接
            images: vec![ImageCard {
                url: "/images/a.jpg".to_string(),
                thumb: "/image-thumbnails/a.jpg".to_string(),
                title: "一只橘猫".to_string(),
                meta: "2026-12-24 · 1 KB".to_string(),
            }],
            page: 1,
            pages: 3,
            prev_href: "/gallery?tab=browse&page=1&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            next_href: "/gallery?tab=browse&page=2&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            has_prev: false,
            has_next: true,
            archives: Vec::new(),
            tab_browse_href: "/gallery?tab=browse&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            tab_archive_href: "/gallery?tab=archive&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            prev_panel_href: "/gallery/panel?tab=browse&page=1&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            next_panel_href: "/gallery/panel?tab=browse&page=2&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            tab_browse_panel_href: "/gallery/panel?tab=browse&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            tab_archive_panel_href: "/gallery/panel?tab=archive&keyword=%E6%A9%98%E7%8C%AB".to_string(),
            keyword: "橘猫".to_string(),
            days: 7,
            accounts: vec![AccountOption {
                id: "11111111-1111-1111-1111-111111111111".to_string(),
                label: "a@b.com".to_string(),
                selected: true,
            }],
            clear_href: "/gallery?tab=browse".to_string(),
            filtered: true,
        };
        let html = GalleryPanel { data }.render().expect("渲染图库面板");

        assert!(html.contains("action=\"/gallery\""), "应有筛选表单：{html}");
        assert!(html.contains("name=\"keyword\""), "应有关键词输入框");
        assert!(html.contains("value=\"橘猫\""), "关键词要回填");
        assert!(html.contains("筛选到"), "有筛选时文案要说明：{html}");
        assert!(
            html.contains("keyword=%E6%A9%98%E7%8C%AB"),
            "翻页/切标签链接必须带着关键词：{html}"
        );
        assert!(html.contains("<option value=\"7\" selected>"), "天数要回填");
    }

    #[test]
    fn empty_filters_produce_empty_suffix() {
        let suffix = ActiveFilters::default().suffix();
        assert!(suffix.is_empty(), "没有筛选时不该往链接里塞空参数：{suffix}");
    }

    #[test]
    fn days_only_counts_when_positive() {
        let filters = ActiveFilters {
            days: 0,
            ..ActiveFilters::default()
        };
        assert!(filters.since().is_none(), "0 天 = 不限时间");
        let filters = ActiveFilters {
            days: 7,
            ..ActiveFilters::default()
        };
        assert!(filters.since().is_some(), "7 天应算出起始时间");
    }
}
