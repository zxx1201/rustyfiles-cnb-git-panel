//! 仓库体积窗口：三列数字（快照 / 历史未压缩 / 压缩后）+ 口径说明。
//!
//! 入口：同步菜单 →「仓库体积…」。数据全部来自 `rf-gitops`，本文件不碰 Git。
//! 扫描在独立线程进行（`rf-gitops` 是阻塞 API），线程通过 channel 回传进度，
//! UI 线程只做「收一条消息 → 改一个字段」，因此扫描期间界面始终可交互。
//!
//! 文案口径（规格 §4.2 要求）：
//! - 「仓库体积（本地对象库 = 已推送历史）」——不能说「远程仓库大小」；
//!   Git 没有远程侧目录体积查询，只能拿本地对象库近似。
//! - 历史列分两种：未压缩内容字节，以及**压缩后**（`%(objectsize:disk)`）实际占用。
//!   后者才接近 CNB/GitHub 网页上显示的仓库大小。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_gitops::size::{DirSize, SizeOptions};
use rf_gitops::{Git, human_bytes};

use crate::theme::Palette;

struct Row {
    dir: String,
    snapshot: u64,
    history: u64,
    packed: u64,
}

struct Outcome {
    rows: Vec<Row>,
    total: DirSize,
    objects: u64,
    from_cache: bool,
    elapsed_ms: u128,
    note: Option<String>,
    error: Option<String>,
}

enum Msg {
    Progress(u64),
    Done(Outcome),
}

#[derive(Clone, PartialEq)]
enum Phase {
    Scanning,
    Done,
    Failed(String),
}

pub struct GitSizeView {
    repo: PathBuf,
    phase: Phase,
    rows: Vec<Row>,
    total: DirSize,
    objects: u64,
    /** 历史扫描已处理的对象数（进度），0 表示还没开始。 */
    done: u64,
    from_cache: bool,
    elapsed_ms: u128,
    note: Option<String>,
    cancel: Arc<AtomicBool>,
    _task: Option<Task<()>>,
}

impl Drop for GitSizeView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl GitSizeView {
    pub fn new(repo: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            repo: PathBuf::new(),
            phase: Phase::Scanning,
            rows: Vec::new(),
            total: DirSize {
                snapshot: 0,
                history: 0,
                packed: 0,
            },
            objects: 0,
            done: 0,
            from_cache: false,
            elapsed_ms: 0,
            note: None,
            cancel: Arc::new(AtomicBool::new(false)),
            _task: None,
        };
        this.set_repo(repo, cx);
        this
    }

    fn set_repo(&mut self, repo: PathBuf, cx: &mut Context<Self>) {
        self.repo = repo;
        self.scan(cx);
    }

    /// 重新扫描：先取消上一次，再起一个线程。
    fn scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.phase = Phase::Scanning;
        self.note = None;
        self.done = 0;
        cx.notify();

        let repo = self.repo.clone();
        let (tx, mut rx) = mpsc::unbounded::<Msg>();
        let tx_progress = tx.clone();
        std::thread::Builder::new()
            .name("rf-git-size".into())
            .spawn(move || {
                let _ = tx.unbounded_send(Msg::Done(scan(&repo, &cancel, &move |n| {
                    let _ = tx_progress.unbounded_send(Msg::Progress(n));
                })));
            })
            .ok();

        self._task = Some(cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.next().await {
                match msg {
                    Msg::Progress(n) => {
                        let _ = this.update(cx, |v, cx| {
                            // 进度值只增不减；节流到每 5000 个对象一次由 rf-gitops 负责。
                            if n > v.done {
                                v.done = n;
                                cx.notify();
                            }
                        });
                    }
                    Msg::Done(out) => {
                        let _ = this.update(cx, |v, cx| {
                            v.apply(out);
                            cx.notify();
                        });
                        break;
                    }
                }
            }
        }));
    }

    fn apply(&mut self, out: Outcome) {
        self.total = out.total;
        self.objects = out.objects;
        self.from_cache = out.from_cache;
        self.elapsed_ms = out.elapsed_ms;
        self.note = out.note;
        self.rows = out.rows;
        self.phase = match out.error {
            Some(e) => Phase::Failed(e),
            None => Phase::Done,
        };
    }

    fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.phase = Phase::Failed("已取消（可再次点『重新扫描』）".to_string());
        cx.notify();
    }
}

fn scan(repo: &Path, cancel: &Arc<AtomicBool>, progress: &dyn Fn(u64)) -> Outcome {
    let started = Instant::now();
    let git = Git::new();
    match rf_gitops::size::measure(
        &git,
        repo,
        &SizeOptions::default(),
        Some(cancel),
        &mut |stage, done| {
            if stage == rf_gitops::size::Stage::History {
                progress(done);
            }
        },
    ) {
        Ok(report) => Outcome {
            rows: report
                .ranked()
                .into_iter()
                .map(|(dir, d)| Row {
                    dir: dir.to_string(),
                    snapshot: d.snapshot,
                    history: d.history,
                    packed: d.packed,
                })
                .collect(),
            total: report.get(""),
            objects: report.objects_scanned,
            from_cache: report.history_from_cache,
            elapsed_ms: started.elapsed().as_millis(),
            note: report.history_error.map(|e| format!("历史列未完成：{e}")),
            error: None,
        },
        Err(e) => Outcome {
            rows: Vec::new(),
            total: DirSize {
                snapshot: 0,
                history: 0,
                packed: 0,
            },
            objects: 0,
            from_cache: false,
            elapsed_ms: started.elapsed().as_millis(),
            note: None,
            error: Some(format!("{e:#}")),
        },
    }
}

impl Render for GitSizeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let scanning = self.phase == Phase::Scanning;

        let heading = div()
            .text_xs()
            .text_color(p.text)
            .child(self.repo.display().to_string());

        let status = match &self.phase {
            Phase::Scanning if self.done > 0 => format!(
                "扫描中…已处理 {} 个对象（历史列）；可随时取消，界面不会锁死",
                self.done
            ),
            Phase::Scanning => "扫描中…正在读对象库（压缩后列与历史列一次算出）".to_string(),
            Phase::Failed(e) => format!("未完成：{e}"),
            Phase::Done if self.from_cache => {
                format!("完成 · 缓存命中 · 用时 {} ms", self.elapsed_ms)
            }
            Phase::Done => format!(
                "完成 · {} 个 blob · 全量扫描 · 用时 {} ms",
                self.objects, self.elapsed_ms
            ),
        };

        let tools = h_flex()
            .gap_3()
            .child(
                div()
                    .id("git-size-rescan")
                    .cursor_pointer()
                    .text_sm()
                    .text_color(p.text)
                    .child("重新扫描")
                    .on_click(cx.listener(|this, _, _, cx| this.scan(cx))),
            )
            .when(scanning, |d| {
                d.child(
                    div()
                        .id("git-size-cancel")
                        .cursor_pointer()
                        .text_sm()
                        .text_color(p.text)
                        .child("取消")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_scan(cx))),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(p.text)
                    .child("缓存：%LOCALAPPDATA%\\rf-gitops\\size（HEAD 或 pack 变化后自动失效）"),
            );

        let header = h_flex()
            .gap_2()
            .child(
                div()
                    .w(px(380.))
                    .text_xs()
                    .text_color(p.text)
                    .child("目录"),
            )
            .child(
                div()
                    .w(px(120.))
                    .text_xs()
                    .text_color(p.text)
                    .child("快照体积"),
            )
            .child(
                div()
                    .w(px(150.))
                    .text_xs()
                    .text_color(p.text)
                    .child("历史内容（未压缩）"),
            )
            .child(
                div()
                    .w(px(150.))
                    .text_xs()
                    .text_color(p.text)
                    .child("历史占用（压缩后 ≈）"),
            );

        let mut list = v_flex().gap_0p5();
        for row in &self.rows {
            list = list.child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .w(px(380.))
                            .text_xs()
                            // 之前漏了颜色：浅色主题下继承黑色，暗色主题下几乎看不见
                            .text_color(p.text)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(row.dir.clone()),
                    )
                    .child(
                        div()
                            .w(px(120.))
                            .text_xs()
                            .text_color(p.text)
                            .child(human_bytes(row.snapshot)),
                    )
                    .child(
                        div()
                            .w(px(150.))
                            .text_xs()
                            .text_color(p.text)
                            .child(if row.history == DirSize::UNKNOWN {
                                "—".to_string()
                            } else {
                                human_bytes(row.history)
                            }),
                    )
                    .child(
                        div()
                            .w(px(150.))
                            .text_xs()
                            .text_color(p.text)
                            .child(if row.packed == DirSize::UNKNOWN {
                                "—".to_string()
                            } else {
                                human_bytes(row.packed)
                            }),
                    ),
            );
        }
        if self.rows.is_empty() && !scanning {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(p.text)
                    .child("没有可显示的目录（仓库可能为空，或扫描未完成）"),
            );
        }

        let known = self.total.history != DirSize::UNKNOWN;
        let total_line = format!(
            "总计：快照 {} · 历史内容（未压缩）{} · 历史占用（压缩后 ≈）{}",
            human_bytes(self.total.snapshot),
            if known {
                human_bytes(self.total.history)
            } else {
                "—".into()
            },
            if known {
                human_bytes(self.total.packed)
            } else {
                "—".into()
            }
        );

        let mut foot = v_flex()
            .gap_0p5()
            .child(div().text_xs().text_color(p.text).child(total_line));
        foot = foot.child(
            div()
                .text_xs()
                .text_color(p.text)
                .child("仓库体积（本地对象库 = 已推送历史）：Git 没有『远程侧目录体积』查询，这里的压缩后数值来自本地对象库，等价于已推送的历史；CNB / GitHub 网页上显示的仓库大小与它同一口径，通常相差几个百分点。"),
        );
        foot = foot.child(
            div()
                .text_xs()
                .text_color(p.text)
                .child("快照 = 当前 HEAD 下该目录被跟踪文件的 blob 字节和；历史内容 = 全部历史 blob 去重后的未压缩字节和（同一内容只计首次出现的路径，所以各目录之和 ≤ 总量）；历史占用（压缩后）= 同一批 blob 在对象库里的实际磁盘字节（`cat-file %(objectsize:disk)`，含 pack 压缩与增量），逐级目录按路径归集。"),
        );
        foot = foot.child(
            div()
                .text_xs()
                .text_color(p.text)
                .child("默认按历史占用（未压缩）降序；『已删除但仍占空间』的目录可用历史内容 − 快照体积 判断。本窗口不修改仓库。"),
        );
        if let Some(note) = &self.note {
            foot = foot.child(div().text_xs().text_color(p.text).child(note.clone()));
        }

        v_flex()
            .p_4()
            .gap_3()
            .size_full()
            .child(heading)
            .child(div().text_xs().text_color(p.text).child(status))
            .child(tools)
            .child(header)
            // 列表占满剩余高度并可滚动，保证底部总计与说明始终可见
            .child(
                v_flex()
                    .id("git-size-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .scrollbar_width(px(10.))
                    .child(list),
            )
            .child(foot)
    }
}

/// 窗口外壳：给内容加一条可拖动/可关闭的标题栏（与 HyperDownload 窗口同一套写法）。
struct GitSizeWindow {
    view: Entity<GitSizeView>,
}

impl Render for GitSizeWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        v_flex()
            .relative()
            .size_full()
            .bg(p.content_bg)
            .child(
                gpui_kit::component::TitleBar::new()
                    .h(crate::theme::TITLEBAR_H)
                    .bg(p.titlebar_bg)
                    .border_color(gpui_kit::transparent_black())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .text_color(p.text)
                            .child("仓库体积（本地对象库 = 已推送历史）"),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.view.clone()))
            .children(crate::prompt::current(window, cx))
    }
}

/// 打开（或聚焦）仓库体积窗口。
pub fn open(repo: PathBuf, cx: &mut App) {
    let bounds = WindowBounds::centered(size(px(1040.), px(720.)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(760.), px(460.))),
        // 与 HyperDownload 等窗口一致：套上主题材质，否则 Palette 的次要文字色在本窗口不可见
        window_background: crate::theme::cleartype_material(WindowBackgroundAppearance::MicaBackdrop),
        ..gpui_kit::component::TitleBar::window_options()
    };
    match cx.open_window(options, move |window, cx| {
        window.set_window_title("仓库体积");
        let repo = repo.clone();
        let view = cx.new(move |cx| GitSizeView::new(repo, cx));
        cx.new(|_| GitSizeWindow { view })
    }) {
        Ok(_) => {}
        Err(e) => log::warn!("git size window: {e:#}"),
    }
}
