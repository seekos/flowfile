use super::{FileEngine, ensure_writable, volume};
use crate::distribution;
use anyhow::{Context as _, Result, bail};
use async_channel::Sender;
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_foundation::{NSActivityOptions, NSObject, NSProcessInfo, NSString};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    error::Error,
    ffi::{CString, OsString},
    fmt, io,
    os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom},
    runtime::Handle,
    sync::Notify,
};

const COPY_BUFFER_SIZE: usize = 256 * 1024;
const ZERO_BLOCK: [u8; 4096] = [0; 4096];
const FAT_MAX_FILE_SIZE: u64 = u32::MAX as u64;
const SCAN_PROGRESS_INTERVAL: usize = 128;
pub(super) const TRANSFER_STAGING_PREFIX: &str = ".flowfile-transfer-";
static TRANSFER_PATH_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static FILE_MUTATION_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static FILE_MUTATIONS: LazyLock<Mutex<Vec<ActiveFileMutation>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

#[cfg(target_os = "macos")]
struct TransferSleepAssertion {
    activity: Retained<NSObject>,
}

// NSProcessInfo activity tokens are safe to end from a different worker thread.
#[cfg(target_os = "macos")]
unsafe impl Send for TransferSleepAssertion {}

#[cfg(target_os = "macos")]
impl TransferSleepAssertion {
    fn begin() -> Self {
        let activity = unsafe {
            NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::NSActivityIdleSystemSleepDisabled,
                &NSString::from_str("FlowFile 文件传输"),
            )
        };
        Self { activity }
    }
}

#[cfg(target_os = "macos")]
impl Drop for TransferSleepAssertion {
    fn drop(&mut self) {
        unsafe { NSProcessInfo::processInfo().endActivity(&self.activity) };
    }
}

#[cfg(not(target_os = "macos"))]
struct TransferSleepAssertion;

#[cfg(not(target_os = "macos"))]
impl TransferSleepAssertion {
    fn begin() -> Self {
        Self
    }
}

struct ActiveFileMutation {
    id: u64,
    paths: Vec<PathBuf>,
}

struct FileMutationGuard {
    id: u64,
}

impl Drop for FileMutationGuard {
    fn drop(&mut self) {
        let mut mutations = FILE_MUTATIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        mutations.retain(|mutation| mutation.id != self.id);
    }
}

fn begin_file_mutation(mut paths: Vec<PathBuf>) -> Result<FileMutationGuard> {
    paths.sort();
    paths.dedup();

    let mut mutations = FILE_MUTATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(conflicting_path) = paths.iter().find(|candidate| {
        mutations.iter().any(|mutation| {
            mutation
                .paths
                .iter()
                .any(|active| mutation_paths_overlap(candidate, active))
        })
    }) {
        bail!(
            "{} 正在被另一个文件操作使用，请完成后重试",
            conflicting_path.display()
        );
    }

    let id = FILE_MUTATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    mutations.push(ActiveFileMutation { id, paths });
    Ok(FileMutationGuard { id })
}

fn mutation_paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TransferMode {
    Copy,
    Move,
}

#[derive(Clone, Debug, Default)]
pub enum ConflictPolicy {
    #[default]
    AutoRename,
    Overwrite(Vec<DestinationConflict>),
    Abort,
}

#[derive(Clone, Debug)]
pub struct DestinationConflict {
    pub path: PathBuf,
    version: Option<ItemVersion>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ItemVersion {
    device: u64,
    inode: u64,
    mode: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    links: u64,
}

impl ItemVersion {
    fn read(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            mode: metadata.mode(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            links: metadata.nlink(),
        }
    }

    fn same_item(self, current: Self) -> bool {
        self.device == current.device && self.inode == current.inode
    }

    fn after_rename(self, current: Self) -> bool {
        Self {
            changed: current.changed,
            ..self
        } == current
    }

    fn after_relocation(self, current: Self, path: &Path) -> bool {
        self.after_rename(current)
            // macOS UDF can update both timestamps and the directory link
            // count on rename. Check the full version immediately before
            // renaming and verify the relocated tree before deleting it.
            || (self.same_item(current)
                && self.mode == current.mode
                && self.size == current.size
                && (self.links == current.links || self.mode & u32::from(libc::S_IFMT) == u32::from(libc::S_IFDIR))
                && volume::inspect_path(path).is_some_and(|volume| volume.filesystem == "udf"))
    }
}

#[derive(Debug)]
struct CompletedBeforeError(usize);

impl fmt::Display for CompletedBeforeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "已完成 {} 个项目", self.0)
    }
}

pub fn completed_before_transfer_error(error: &anyhow::Error) -> usize {
    error
        .downcast_ref::<CompletedBeforeError>()
        .map_or(0, |count| count.0)
}

#[derive(Clone, Debug)]
pub struct TransferProgress {
    pub current_file: String,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub speed_bytes_per_second: f64,
}

#[derive(Clone, Debug)]
pub struct TransferControl {
    state: Arc<TransferControlState>,
}

#[derive(Debug)]
struct TransferControlState {
    paused: AtomicBool,
    cancelled: AtomicBool,
    wake: Notify,
}

impl Default for TransferControl {
    fn default() -> Self {
        Self {
            state: Arc::new(TransferControlState {
                paused: AtomicBool::new(false),
                cancelled: AtomicBool::new(false),
                wake: Notify::new(),
            }),
        }
    }
}

impl TransferControl {
    pub fn pause(&self) {
        if !self.is_cancelled() {
            self.state.paused.store(true, Ordering::Release);
        }
    }

    pub fn resume(&self) {
        self.state.paused.store(false, Ordering::Release);
        self.state.wake.notify_waiters();
    }

    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        self.state.paused.store(false, Ordering::Release);
        self.state.wake.notify_waiters();
    }

    pub fn is_paused(&self) -> bool {
        self.state.paused.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    async fn checkpoint(&self) -> Result<()> {
        loop {
            // Register before inspecting the flags, so a concurrent resume
            // or cancel cannot fall between the check and the wait.
            let wake = self.state.wake.notified();
            if self.is_cancelled() {
                return Err(TransferCancelled.into());
            }
            if !self.is_paused() {
                return Ok(());
            }
            wake.await;
        }
    }
}

#[derive(Debug)]
struct TransferCancelled;

impl fmt::Display for TransferCancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("文件传输已停止")
    }
}

impl Error for TransferCancelled {}

pub fn is_transfer_cancelled(error: &anyhow::Error) -> bool {
    error.downcast_ref::<TransferCancelled>().is_some()
}

#[derive(Clone)]
pub struct FileOperationEngine {
    runtime: Handle,
}

impl FileOperationEngine {
    pub fn new(file_engine: &FileEngine) -> Self {
        Self {
            runtime: file_engine.runtime_handle(),
        }
    }

    pub async fn transfer(
        &self,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        mode: TransferMode,
        conflict_policy: ConflictPolicy,
        progress: Sender<TransferProgress>,
        control: TransferControl,
    ) -> Result<Vec<PathBuf>> {
        self.runtime
            .spawn(async move {
                let _sleep_assertion = TransferSleepAssertion::begin();
                execute_transfer_controlled(
                    sources,
                    destination,
                    mode,
                    conflict_policy,
                    progress,
                    control,
                )
                .await
            })
            .await
            .context("文件传输任务异常终止")?
    }

    pub async fn destination_conflicts(
        &self,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        mode: TransferMode,
    ) -> Result<Vec<DestinationConflict>> {
        self.runtime
            .spawn(async move { find_destination_conflicts(sources, destination, mode).await })
            .await
            .context("同名项目检查任务异常终止")?
    }

    pub async fn create_directory(&self, parent: PathBuf, name: String) -> Result<PathBuf> {
        self.runtime
            .spawn(async move {
                ensure_writable(&parent)?;
                validate_file_name(&name)?;
                let path = available_path(&parent.join(name)).await?;
                let _guard = begin_file_mutation(vec![path.clone()])?;
                fs::create_dir(&path)
                    .await
                    .with_context(|| format!("无法创建文件夹 {}", path.display()))?;
                Ok(path)
            })
            .await
            .context("新建文件夹任务异常终止")?
    }

    pub async fn create_text_file(&self, parent: PathBuf, name: String) -> Result<PathBuf> {
        self.runtime
            .spawn(async move {
                ensure_writable(&parent)?;
                validate_file_name(&name)?;
                let path = available_path(&parent.join(name)).await?;
                let _guard = begin_file_mutation(vec![path.clone()])?;
                fs::File::create(&path)
                    .await
                    .with_context(|| format!("无法创建文件 {}", path.display()))?;
                Ok(path)
            })
            .await
            .context("新建文件任务异常终止")?
    }

    pub async fn rename(&self, source: PathBuf, new_name: String) -> Result<PathBuf> {
        self.runtime
            .spawn(async move { rename_path(source, new_name).await })
            .await
            .context("重命名任务异常终止")?
    }

    pub async fn move_to_trash(&self, paths: Vec<PathBuf>) -> Result<()> {
        self.runtime
            .spawn(async move {
                let _guard = begin_file_mutation(paths.clone())?;
                tokio::task::spawn_blocking(move || {
                    for path in &paths {
                        ensure_writable(path)?;
                    }
                    move_paths_to_trash(&paths)
                })
                .await
                .context("废纸篓后台任务异常终止")?
            })
            .await
            .context("废纸篓任务异常终止")?
    }

    pub async fn delete_permanently(&self, paths: Vec<PathBuf>) -> Result<()> {
        self.runtime
            .spawn(async move {
                let _guard = begin_file_mutation(paths.clone())?;
                for path in paths {
                    ensure_writable(&path)?;
                    let metadata = fs::symlink_metadata(&path)
                        .await
                        .with_context(|| format!("无法读取 {}", path.display()))?;
                    if metadata.is_dir() {
                        fs::remove_dir_all(&path)
                            .await
                            .with_context(|| format!("无法删除文件夹 {}", path.display()))?;
                    } else {
                        fs::remove_file(&path)
                            .await
                            .with_context(|| format!("无法删除文件 {}", path.display()))?;
                    }
                }
                Ok(())
            })
            .await
            .context("永久删除任务异常终止")?
    }

    pub async fn show_info(&self, path: PathBuf) -> Result<()> {
        if distribution::is_app_store() {
            anyhow::bail!("Mac App Store 版不通过 AppleScript 打开访达简介窗口");
        }
        self.runtime
            .spawn_blocking(move || {
                let status = Command::new("/usr/bin/osascript")
                    .args([
                        "-e",
                        "on run argv",
                        "-e",
                        "tell application \"Finder\" to open information window of (POSIX file (item 1 of argv) as alias)",
                        "-e",
                        "end run",
                    ])
                    .arg(path)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .context("无法调用 Finder 显示简介")?;
                if !status.success() {
                    bail!("Finder 无法显示所选项目的简介");
                }
                Ok(())
            })
            .await
            .context("显示简介任务异常终止")?
    }
}

async fn rename_path(source: PathBuf, new_name: String) -> Result<PathBuf> {
    ensure_writable(&source)?;
    validate_file_name(&new_name)?;
    let parent = source.parent().context("无法确定文件所在目录")?;
    let destination = parent.join(new_name);
    if source == destination {
        return Ok(source);
    }
    let _guard = begin_file_mutation(vec![source.clone(), destination.clone()])?;
    if fs::try_exists(&destination).await? {
        bail!("目标名称已存在：{}", destination.display());
    }
    fs::rename(&source, &destination).await.with_context(|| {
        format!(
            "无法将 {} 重命名为 {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(destination)
}

struct TransferPlan {
    entries: Vec<PlanEntry>,
    total_bytes: u64,
}

struct PreparedTransfer {
    source: PathBuf,
    source_version: ItemVersion,
    destination: PathBuf,
    replacement: Option<ItemVersion>,
    plan: Option<TransferPlan>,
}

struct CopyContext<'a> {
    progress: &'a Sender<TransferProgress>,
    total_bytes: u64,
    bytes_done: &'a mut u64,
    started: Instant,
    destination_is_smb: bool,
    preserve_sparse_files: bool,
    control: &'a TransferControl,
}

struct PlanEntry {
    relative: PathBuf,
    kind: PlanEntryKind,
    version: ItemVersion,
    is_sparse: bool,
    children: Vec<OsString>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlanEntryKind {
    Directory,
    File,
    Symlink,
}

async fn execute_transfer_controlled(
    sources: Vec<PathBuf>,
    destination: PathBuf,
    mode: TransferMode,
    conflict_policy: ConflictPolicy,
    progress: Sender<TransferProgress>,
    control: TransferControl,
) -> Result<Vec<PathBuf>> {
    control.checkpoint().await?;
    if sources.is_empty() {
        bail!("没有可传输的项目");
    }
    let destination = fs::canonicalize(&destination)
        .await
        .with_context(|| format!("目标目录不存在：{}", destination.display()))?;
    ensure_writable(&destination)?;
    let destination_metadata = fs::metadata(&destination).await?;
    if !destination_metadata.is_dir() {
        bail!("目标不是文件夹：{}", destination.display());
    }
    let destination_volume = volume::inspect_path(&destination);
    let destination_is_smb = destination_volume
        .as_ref()
        .is_some_and(|volume| volume.is_smb());
    let destination_is_fat = destination_volume
        .as_ref()
        .is_some_and(|volume| volume.is_fat());
    let preserve_sparse_files =
        destination_volume.is_some_and(|volume| volume.filesystem == "apfs");

    let mut roots = Vec::with_capacity(sources.len());
    let mut reserved_destinations = HashSet::new();
    for (index, source) in sources.into_iter().enumerate() {
        control.checkpoint().await?;
        let checked_items = index + 1;
        if checked_items == 1 || checked_items.is_multiple_of(SCAN_PROGRESS_INTERVAL) {
            send_preparation_progress(&progress, format!("正在检查 {checked_items} 个项目"));
        }
        let name = source.file_name().context("无法确定源文件名称")?;
        let parent = source
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = fs::canonicalize(parent)
            .await
            .with_context(|| format!("无法解析源项目的上一级目录 {}", source.display()))?;
        let mut source = parent.join(name);
        if mode == TransferMode::Move {
            ensure_writable(&parent)?;
            if parent == destination {
                bail!("源文件已经位于目标文件夹中");
            }
        }
        let metadata = fs::symlink_metadata(&source)
            .await
            .with_context(|| format!("无法读取 {}", source.display()))?;
        if metadata.is_dir() {
            source = fs::canonicalize(&source).await?;
            if destination.starts_with(&source) {
                bail!("不能将文件夹传输到自身内部：{}", source.display());
            }
        }
        let source_version = ItemVersion::read(&metadata);
        let (target, replacement) = select_destination_root(
            &source,
            &destination,
            &conflict_policy,
            &reserved_destinations,
        )
        .await?;
        if replacement.is_some_and(|existing| source_version.same_item(existing)) {
            bail!("源项目和目标是同一个项目：{}", source.display());
        }
        reserved_destinations.insert(target.clone());
        roots.push(PreparedTransfer {
            source,
            source_version,
            destination: target,
            replacement,
            plan: None,
        });
    }
    send_preparation_progress(&progress, format!("正在检查 {} 个项目", roots.len()));

    let mut source_paths: Vec<_> = roots.iter().map(|root| root.source.as_path()).collect();
    source_paths.sort_unstable();
    for pair in source_paths.windows(2) {
        if pair[1].starts_with(pair[0]) {
            bail!("传输列表中包含重复项目或上下级目录：{}", pair[1].display());
        }
    }
    for root in &roots {
        let target = root.destination.as_path();
        let index = source_paths.partition_point(|source| *source < target);
        if source_paths
            .get(index)
            .is_some_and(|source| source.starts_with(target))
            || target
                .ancestors()
                .any(|ancestor| source_paths.binary_search(&ancestor).is_ok())
        {
            bail!("目标与本次传输的源路径重叠：{}", root.destination.display());
        }
    }
    let mutation_paths = roots
        .iter()
        .flat_map(|root| [root.source.clone(), root.destination.clone()])
        .collect();
    let _guard = begin_file_mutation(mutation_paths)?;

    // Complete all planning before the first same-volume rename. Same-volume
    // moves retain the native path, including entries that cannot be copied.
    let mut scanned_items = 0;
    for root in &mut roots {
        control.checkpoint().await?;
        if mode == TransferMode::Copy || root.source_version.device != destination_metadata.dev() {
            let plan = build_plan(
                root.source.clone(),
                destination_is_fat,
                &control,
                &progress,
                &mut scanned_items,
            )
            .await?;
            if plan.entries[0].version != root.source_version {
                bail!("传输期间源项目发生变化：{}", root.source.display());
            }
            if mode == TransferMode::Move
                && plan
                    .entries
                    .iter()
                    .any(|entry| entry.version.device != root.source_version.device)
            {
                bail!("无法移动包含其他挂载卷的目录：{}", root.source.display());
            }
            root.plan = Some(plan);
        }
    }
    let total_bytes = roots
        .iter()
        .filter_map(|root| root.plan.as_ref())
        .map(|plan| plan.total_bytes)
        .sum();
    let started = Instant::now();
    let mut bytes_done = 0;
    let mut destinations = Vec::with_capacity(roots.len());
    send_progress(&progress, "准备传输", bytes_done, total_bytes, started);

    // Detaching selected hard links can only change ctime and the link count
    // of the other selected names. Account for those changes between items.
    let mut removed_links = HashMap::new();
    let mut published_links = HashMap::new();
    for root in roots {
        let context = CopyContext {
            progress: &progress,
            total_bytes,
            bytes_done: &mut bytes_done,
            started,
            destination_is_smb,
            preserve_sparse_files,
            control: &control,
        };
        let result = transfer_item(
            &root,
            mode,
            context,
            &mut published_links,
            &mut removed_links,
        )
        .await;
        match result {
            Ok(()) => destinations.push(root.destination),
            Err(error) if destinations.is_empty() => return Err(error),
            Err(error) => return Err(error).context(CompletedBeforeError(destinations.len())),
        }
    }

    if total_bytes == 0 {
        send_progress(&progress, "完成", 1, 1, started);
    }
    Ok(destinations)
}

async fn transfer_item(
    root: &PreparedTransfer,
    mode: TransferMode,
    mut context: CopyContext<'_>,
    published_links: &mut HashMap<(u64, u64), PublishedLink>,
    removed_links: &mut HashMap<(u64, u64), u64>,
) -> Result<()> {
    context.control.checkpoint().await?;
    let stage = create_transfer_directory(&root.destination).await?;
    let payload = stage.join("item");
    let backup = stage.join("original");
    let result = async {
        if let Some(plan) = &root.plan {
            let copied = copy_plan(
                plan,
                &root.source,
                &payload,
                &mut context,
                published_links,
                removed_links,
            )
            .await?;
            context.control.checkpoint().await?;
            validate_plan(plan, &root.source, None, removed_links).await?;
            context.control.checkpoint().await?;

            // Move the original tree out of the way without deleting any part
            // of it. A failed commit can restore it with a single rename.
            let detached = if mode == TransferMode::Move {
                let before = entry_version(&root.source)
                    .await?
                    .filter(|current| {
                        matches_source_version(plan.entries[0].version, *current, removed_links)
                    })
                    .context("待移动的源项目在暂存前发生变化")?;
                let source_stage = create_transfer_directory(&root.source).await?;
                let detached = source_stage.join("item");
                if let Err(error) =
                    rename_checked(&root.source, &detached, Some(before), true).await
                {
                    let _ = fs::remove_dir(&source_stage).await;
                    return Err(error)
                        .with_context(|| format!("无法暂存源项目 {}", root.source.display()));
                }
                let relocated = async {
                    let version = entry_version(&detached)
                        .await?
                        .filter(|current| before.after_relocation(*current, &detached))
                        .context("待移动的源项目在暂存时发生变化")?;
                    validate_plan(plan, &detached, Some(version), removed_links).await?;
                    Ok(version)
                }
                .await;
                match relocated {
                    Ok(version) => Some((detached, version)),
                    Err(error) => {
                        return Err(restore_detached_source(&detached, &root.source, error).await);
                    }
                }
            } else {
                None
            };

            if let Err(error) =
                commit_staged_transfer(&payload, &root.destination, root.replacement, &backup).await
            {
                return Err(match detached {
                    Some((detached, _)) => {
                        restore_detached_source(&detached, &root.source, error).await
                    }
                    None => error,
                });
            }

            let finalization = finish_metadata(&root.destination, copied.flags).await;
            if let Err(error) = finalization {
                let error = error.context(format!("目标内容已写入 {}", root.destination.display()));
                let error = if root.replacement.is_some() {
                    error.context(format!("原目标备份保存在 {}", backup.display()))
                } else {
                    error
                };
                return Err(match detached {
                    Some((detached, _)) => {
                        restore_detached_source(&detached, &root.source, error).await
                    }
                    None => error,
                });
            }
            for (identity, relative) in copied.links {
                let path = item_path(&root.destination, &relative).into_owned();
                if let Ok(Some(version)) = entry_version(&path).await {
                    published_links.insert(identity, PublishedLink { path, version });
                }
            }
            let source_cleanup = if let Some((detached, version)) = detached {
                remove_detached_source(plan, &detached, version, removed_links).await
            } else {
                Ok(())
            };
            let backup_cleanup = remove_backup(&backup).await;
            match (source_cleanup, backup_cleanup) {
                (Err(source), Err(backup)) => Err(anyhow::anyhow!("{source:#}，{backup:#}")),
                (Err(error), _) | (_, Err(error)) => Err(error),
                _ => Ok(()),
            }
        } else {
            verify_version(&root.source, root.source_version, removed_links).await?;
            context.control.checkpoint().await?;
            commit_staged_transfer(&root.source, &root.destination, root.replacement, &backup)
                .await?;
            if root.source_version.links > 1
                && root.source_version.mode & u32::from(libc::S_IFMT) == u32::from(libc::S_IFREG)
            {
                removed_links
                    .entry((root.source_version.device, root.source_version.inode))
                    .or_default();
            }
            remove_backup(&backup).await
        }
    }
    .await;

    let result = match result {
        Ok(()) => Ok(()),
        Err(error) => match remove_existing(&payload).await {
            Ok(()) => Err(error),
            Err(cleanup) => Err(anyhow::anyhow!(
                "{error:#}，无法清理临时项目 {}：{cleanup:#}",
                payload.display()
            )),
        },
    };
    // A backup that could not be restored or removed remains available here.
    let _ = fs::remove_dir(stage).await;
    result
}

fn item_path<'a>(root: &'a Path, relative: &'a Path) -> std::borrow::Cow<'a, Path> {
    if relative.as_os_str().is_empty() {
        root.into()
    } else {
        root.join(relative).into()
    }
}

fn operation_not_supported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || error
            .raw_os_error()
            .is_some_and(|code| [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS].contains(&code))
}

async fn verify_version(
    path: &Path,
    expected: ItemVersion,
    removed_links: &HashMap<(u64, u64), u64>,
) -> Result<()> {
    let unchanged = entry_version(path)
        .await?
        .is_some_and(|current| matches_source_version(expected, current, removed_links));
    if !unchanged {
        bail!("传输期间源项目发生变化：{}", path.display());
    }
    Ok(())
}

fn matches_source_version(
    mut expected: ItemVersion,
    current: ItemVersion,
    removed_links: &HashMap<(u64, u64), u64>,
) -> bool {
    if let Some(removed) = removed_links.get(&(expected.device, expected.inode)) {
        expected.links = expected.links.saturating_sub(*removed);
        expected.after_rename(current)
    } else {
        expected == current
    }
}

async fn validate_plan(
    plan: &TransferPlan,
    root: &Path,
    relocated_root: Option<ItemVersion>,
    removed_links: &HashMap<(u64, u64), u64>,
) -> Result<()> {
    for entry in &plan.entries {
        let path = item_path(root, &entry.relative);
        verify_plan_entry(&path, entry, relocated_root, removed_links).await?;
        if entry.kind == PlanEntryKind::Directory {
            let mut directory = fs::read_dir(&path).await?;
            let mut count = 0;
            while let Some(child) = directory.next_entry().await? {
                if entry.children.binary_search(&child.file_name()).is_err() {
                    bail!("传输期间源目录内容发生变化：{}", path.display());
                }
                count += 1;
            }
            if count != entry.children.len() {
                bail!("传输期间源目录内容发生变化：{}", path.display());
            }
        }
    }
    Ok(())
}

async fn verify_plan_entry(
    path: &Path,
    entry: &PlanEntry,
    relocated_root: Option<ItemVersion>,
    removed_links: &HashMap<(u64, u64), u64>,
) -> Result<()> {
    if entry.relative.as_os_str().is_empty()
        && let Some(version) = relocated_root
    {
        if entry_version(path).await? != Some(version) {
            bail!("传输期间源项目发生变化：{}", path.display());
        }
        return Ok(());
    }
    verify_version(path, entry.version, removed_links).await
}

async fn restore_detached_source(
    detached: &Path,
    source: &Path,
    error: anyhow::Error,
) -> anyhow::Error {
    match rename_without_replacing(detached, source).await {
        Ok(()) => {
            if let Some(parent) = detached.parent() {
                let _ = fs::remove_dir(parent).await;
            }
            error
        }
        Err(restore_error) => anyhow::anyhow!(
            "{error:#}，无法恢复源项目 {}：{restore_error}，源项目保存在 {}",
            source.display(),
            detached.display()
        ),
    }
}

async fn remove_detached_source(
    plan: &TransferPlan,
    detached: &Path,
    relocated_root: ItemVersion,
    removed_links: &mut HashMap<(u64, u64), u64>,
) -> Result<()> {
    let result = async {
        validate_plan(plan, detached, Some(relocated_root), removed_links).await?;
        // Never recursively remove unscanned entries that may have been
        // created by another process holding an open directory handle.
        for entry in plan.entries.iter().rev() {
            let path = item_path(detached, &entry.relative);
            let metadata = fs::symlink_metadata(&path).await?;
            let observed = ItemVersion::read(&metadata);
            if !entry.version.same_item(observed) {
                bail!("待清理的源项目发生变化：{}", path.display());
            }
            if entry.kind == PlanEntryKind::Directory {
                fs::remove_dir(&path).await?;
            } else {
                verify_plan_entry(&path, entry, Some(relocated_root), removed_links).await?;
                fs::remove_file(&path).await?;
                if entry.version.links > 1 && entry.kind == PlanEntryKind::File {
                    *removed_links
                        .entry((entry.version.device, entry.version.inode))
                        .or_default() += 1;
                }
            }
        }
        Ok(())
    }
    .await;
    if result.is_ok()
        && let Some(parent) = detached.parent()
    {
        let _ = fs::remove_dir(parent).await;
    }
    result.with_context(|| {
        format!(
            "目标已完整写入，源项目未能清理，剩余内容保存在 {}",
            detached.display()
        )
    })
}

#[cfg(test)]
async fn execute_transfer(
    sources: Vec<PathBuf>,
    destination: PathBuf,
    mode: TransferMode,
    conflict_policy: ConflictPolicy,
    progress: Sender<TransferProgress>,
) -> Result<Vec<PathBuf>> {
    execute_transfer_controlled(
        sources,
        destination,
        mode,
        conflict_policy,
        progress,
        TransferControl::default(),
    )
    .await
}

async fn entry_version(path: &Path) -> io::Result<Option<ItemVersion>> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(Some(ItemVersion::read(&metadata))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn select_destination_root(
    source_root: &Path,
    destination: &Path,
    conflict_policy: &ConflictPolicy,
    reserved_destinations: &HashSet<PathBuf>,
) -> Result<(PathBuf, Option<ItemVersion>)> {
    let name = source_root.file_name().context("无法确定源文件名称")?;
    let desired = destination.join(name);
    match conflict_policy {
        ConflictPolicy::AutoRename => Ok((
            available_path_with_reserved(&desired, reserved_destinations).await?,
            None,
        )),
        ConflictPolicy::Overwrite(_) if reserved_destinations.contains(&desired) => Ok((
            available_path_with_reserved(&desired, reserved_destinations).await?,
            None,
        )),
        ConflictPolicy::Overwrite(conflicts) => {
            let approved = conflicts
                .iter()
                .find(|conflict| conflict.path == desired)
                .and_then(|conflict| conflict.version);
            verify_destination(&desired, approved).await?;
            Ok((desired, approved))
        }
        ConflictPolicy::Abort => {
            if reserved_destinations.contains(&desired) {
                bail!("目标名称已存在：{}", desired.display());
            }
            verify_destination(&desired, None).await?;
            Ok((desired, None))
        }
    }
}

async fn verify_destination(destination: &Path, approved: Option<ItemVersion>) -> Result<()> {
    if entry_version(destination).await? != approved {
        bail!(
            "目标名称已被占用或项目已发生变化：{}",
            destination.display()
        );
    }
    Ok(())
}

async fn find_destination_conflicts(
    sources: Vec<PathBuf>,
    destination: PathBuf,
    mode: TransferMode,
) -> Result<Vec<DestinationConflict>> {
    let destination = fs::canonicalize(&destination)
        .await
        .with_context(|| format!("目标目录不存在：{}", destination.display()))?;
    if !fs::metadata(&destination).await?.is_dir() {
        bail!("目标不是文件夹：{}", destination.display());
    }

    let mut destinations = HashSet::new();
    let mut conflicts = Vec::new();
    let mut recorded_conflicts = HashSet::new();
    for source in sources {
        if mode == TransferMode::Move
            && let Some(parent) = source.parent()
            && fs::canonicalize(parent).await.ok().as_deref() == Some(destination.as_path())
        {
            bail!("源文件已经位于目标文件夹中");
        }
        let name = source.file_name().context("无法确定源文件名称")?;
        let path = destination.join(name);
        let reserved = !destinations.insert(path.clone());
        let version = entry_version(&path).await?;
        if (reserved || version.is_some()) && recorded_conflicts.insert(path.clone()) {
            conflicts.push(DestinationConflict { path, version });
        }
    }
    Ok(conflicts)
}

async fn rename_without_replacing(source: &Path, destination: &Path) -> io::Result<()> {
    rename_checked(source, destination, None, false).await
}

#[cfg(target_os = "macos")]
async fn rename_checked(
    source: &Path,
    destination: &Path,
    expected: Option<ItemVersion>,
    private_destination: bool,
) -> io::Result<()> {
    let source = source.to_owned();
    let destination = destination.to_owned();
    tokio::task::spawn_blocking(move || {
        let from = CString::new(source.as_os_str().as_bytes())?;
        let to = CString::new(destination.as_os_str().as_bytes())?;
        verify_rename_source(&source, expected)?;
        // SAFETY: Both paths are NUL-terminated and valid during the call.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !operation_not_supported(&error) {
            return Err(error);
        }
        if private_destination {
            match std::fs::symlink_metadata(&destination) {
                Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            verify_rename_source(&source, expected)?;
            return std::fs::rename(&source, &destination);
        }
        rename_over_reservation(&source, &destination, expected)
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(target_os = "macos")]
fn verify_rename_source(source: &Path, expected: Option<ItemVersion>) -> io::Result<()> {
    if let Some(expected) = expected {
        let observed = ItemVersion::read(&std::fs::symlink_metadata(source)?);
        if observed != expected {
            return Err(io::Error::other("待重命名的项目在传输期间发生变化"));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn rename_over_reservation(
    source: &Path,
    destination: &Path,
    expected: Option<ItemVersion>,
) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, symlink};

    // Some mounted filesystems implement plain rename but reject RENAME_EXCL.
    // Claim the name atomically before using rename, even for a broken link.
    let directory = std::fs::symlink_metadata(source)?.is_dir();
    let reserved = if directory {
        std::fs::DirBuilder::new().mode(0o700).create(destination)?;
        ItemVersion::read(&std::fs::symlink_metadata(destination)?)
    } else {
        // A self-referencing symlink also blocks ordinary opens of the
        // reservation until the staged data replaces it.
        let name = destination.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        match symlink(name, destination) {
            Ok(()) => ItemVersion::read(&std::fs::symlink_metadata(destination)?),
            Err(error)
                if operation_not_supported(&error)
                    || error.kind() == io::ErrorKind::PermissionDenied =>
            {
                let file = std::fs::File::create_new(destination)?;
                ItemVersion::read(&file.metadata()?)
            }
            Err(error) => return Err(error),
        }
    };
    if ItemVersion::read(&std::fs::symlink_metadata(destination)?) != reserved {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let result =
        verify_rename_source(source, expected).and_then(|()| std::fs::rename(source, destination));
    if let Err(error) = result {
        // Leave any replacement or newly populated directory alone.
        if std::fs::symlink_metadata(destination)
            .is_ok_and(|metadata| ItemVersion::read(&metadata) == reserved)
        {
            if directory {
                let _ = std::fs::remove_dir(destination);
            } else {
                let _ = std::fs::remove_file(destination);
            }
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
async fn rename_checked(
    _source: &Path,
    _destination: &Path,
    _expected: Option<ItemVersion>,
    _private_destination: bool,
) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

async fn build_plan(
    source_root: PathBuf,
    destination_is_fat: bool,
    control: &TransferControl,
    progress: &Sender<TransferProgress>,
    scanned_items: &mut usize,
) -> Result<TransferPlan> {
    let mut entries = Vec::new();
    let mut stack = vec![(source_root, PathBuf::new())];
    let mut total_bytes = 0_u64;

    while let Some((source, relative)) = stack.pop() {
        control.checkpoint().await?;
        *scanned_items += 1;
        if *scanned_items == 1 || (*scanned_items).is_multiple_of(SCAN_PROGRESS_INTERVAL) {
            send_scan_progress(progress, *scanned_items);
        }
        let metadata = fs::symlink_metadata(&source)
            .await
            .with_context(|| format!("无法读取 {}", source.display()))?;
        let mut children = Vec::new();
        let kind = if metadata.is_symlink() {
            PlanEntryKind::Symlink
        } else if metadata.is_dir() {
            let mut directory = fs::read_dir(&source).await?;
            while let Some(entry) = directory.next_entry().await? {
                let name = entry.file_name();
                stack.push((entry.path(), relative.join(&name)));
                children.push(name);
            }
            children.sort_unstable();
            PlanEntryKind::Directory
        } else if metadata.is_file() {
            let size = metadata.len();
            if destination_is_fat && size > FAT_MAX_FILE_SIZE {
                bail!(
                    "目标 FAT 卷的单文件上限为 4 GiB 减 1 字节：{}",
                    source.display()
                );
            }
            total_bytes += size;
            PlanEntryKind::File
        } else {
            bail!("不支持复制此类型的文件：{}", source.display());
        };
        entries.push(PlanEntry {
            relative,
            kind,
            version: ItemVersion::read(&metadata),
            // macOS reports allocated blocks in units of 512 bytes.
            is_sparse: kind == PlanEntryKind::File
                && metadata.blocks().saturating_mul(512) < metadata.len(),
            children,
        });
    }
    send_scan_progress(progress, *scanned_items);

    entries.sort_by_key(|entry| entry.kind != PlanEntryKind::Directory);
    Ok(TransferPlan {
        entries,
        total_bytes,
    })
}

#[derive(Default)]
struct CopiedEntries {
    links: HashMap<(u64, u64), PathBuf>,
    flags: Vec<(PathBuf, u32)>,
}

struct PublishedLink {
    path: PathBuf,
    version: ItemVersion,
}

async fn copy_plan(
    plan: &TransferPlan,
    source_root: &Path,
    destination_root: &Path,
    context: &mut CopyContext<'_>,
    published_links: &HashMap<(u64, u64), PublishedLink>,
    removed_links: &HashMap<(u64, u64), u64>,
) -> Result<CopiedEntries> {
    let mut copied = CopiedEntries::default();
    for entry in &plan.entries {
        context.control.checkpoint().await?;
        let source = item_path(source_root, &entry.relative);
        let destination = item_path(destination_root, &entry.relative);
        verify_version(&source, entry.version, removed_links).await?;
        match entry.kind {
            PlanEntryKind::Directory => {
                fs::create_dir(&destination).await.with_context(|| {
                    format!(
                        "无法创建目标文件夹 {}，请检查名称是否冲突",
                        source.display()
                    )
                })?;
                // Directory metadata is applied after all of its children.
                continue;
            }
            PlanEntryKind::File => {
                let identity = (entry.version.device, entry.version.inode);
                if entry.version.links > 1 {
                    let previous = if let Some(relative) = copied.links.get(&identity) {
                        Some(item_path(destination_root, relative))
                    } else if let Some(previous) = published_links.get(&identity) {
                        entry_version(&previous.path)
                            .await?
                            .filter(|current| {
                                previous.version.same_item(*current)
                                    && previous.version.size == current.size
                                    && previous.version.modified == current.modified
                            })
                            .map(|_| previous.path.as_path().into())
                    } else {
                        None
                    };
                    if let Some(previous) = previous {
                        match fs::hard_link(previous, &destination).await {
                            Ok(()) => {
                                *context.bytes_done += entry.version.size;
                                report_file_progress(context, &source);
                                continue;
                            }
                            Err(error)
                                if operation_not_supported(&error)
                                    || error.kind() == io::ErrorKind::PermissionDenied
                                    || error.raw_os_error() == Some(libc::EXDEV) => {}
                            Err(error) => {
                                return Err(error).with_context(|| {
                                    format!("无法创建目标硬链接 {}", source.display())
                                });
                            }
                        }
                    }
                    copied
                        .links
                        .entry(identity)
                        .or_insert_with(|| entry.relative.clone());
                }
                copy_file_streamed(entry, &source, &destination, context, removed_links).await?;
            }
            PlanEntryKind::Symlink => {
                let target = fs::read_link(&source)
                    .await
                    .with_context(|| format!("无法读取符号链接 {}", source.display()))?;
                fs::symlink(&target, &destination).await.with_context(|| {
                    format!(
                        "无法复制符号链接 {}，请检查目标格式和名称冲突",
                        source.display()
                    )
                })?;
            }
        }
        context.control.checkpoint().await?;
        let flags = copy_metadata(
            source.into_owned(),
            destination.into_owned(),
            entry.kind == PlanEntryKind::Symlink,
            context.destination_is_smb,
        )
        .await?;
        if let Some(flags) = flags {
            copied.flags.push((entry.relative.clone(), flags));
        }
    }

    for entry in plan
        .entries
        .iter()
        .rev()
        .filter(|entry| entry.kind == PlanEntryKind::Directory)
    {
        context.control.checkpoint().await?;
        let flags = copy_metadata(
            item_path(source_root, &entry.relative).into_owned(),
            item_path(destination_root, &entry.relative).into_owned(),
            false,
            context.destination_is_smb,
        )
        .await?;
        if let Some(flags) = flags {
            copied.flags.push((entry.relative.clone(), flags));
        }
    }
    Ok(copied)
}

fn report_file_progress(context: &CopyContext<'_>, source: &Path) {
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("文件");
    send_progress(
        context.progress,
        name,
        *context.bytes_done,
        context.total_bytes,
        context.started,
    );
}

async fn copy_file_streamed(
    entry: &PlanEntry,
    source_path: &Path,
    destination: &Path,
    context: &mut CopyContext<'_>,
    removed_links: &HashMap<(u64, u64), u64>,
) -> Result<()> {
    let mut source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source_path)
        .await
        .with_context(|| format!("无法打开源文件 {}", source_path.display()))?;
    let metadata = source.metadata().await?;
    if !matches_source_version(entry.version, ItemVersion::read(&metadata), removed_links) {
        bail!("传输期间源项目发生变化：{}", source_path.display());
    }

    let mut output = fs::File::create_new(destination).await.with_context(|| {
        format!(
            "无法创建目标文件 {}，请检查名称是否冲突",
            source_path.display()
        )
    })?;
    let size = entry.version.size;
    let buffer_len = COPY_BUFFER_SIZE.min(usize::try_from(size.max(1)).unwrap_or(usize::MAX));
    let mut buffer = vec![0_u8; buffer_len];
    let preserve_holes = context.preserve_sparse_files && entry.is_sparse;
    let mut copied = 0;
    let mut skipping_hole = false;
    report_file_progress(context, source_path);

    while copied < size {
        context.control.checkpoint().await?;
        let limit = (size - copied).min(buffer_len as u64) as usize;
        let read = source
            .read(&mut buffer[..limit])
            .await
            .context("无法读取源文件")?;
        if read == 0 {
            bail!("传输期间源文件已缩短：{}", source_path.display());
        }
        let chunk = &buffer[..read];
        if preserve_holes
            && chunk
                .chunks(ZERO_BLOCK.len())
                .all(|block| block == &ZERO_BLOCK[..block.len()])
        {
            skipping_hole = true;
        } else {
            if skipping_hole {
                // Seek once for a run of zero chunks so APFS leaves it unallocated.
                output
                    .seek(SeekFrom::Start(copied))
                    .await
                    .context("无法定位目标文件写入位置")?;
                skipping_hole = false;
            }
            output.write_all(chunk).await.context("无法写入目标文件")?;
        }
        copied += read as u64;
        *context.bytes_done += read as u64;
        report_file_progress(context, source_path);
    }

    context.control.checkpoint().await?;
    if !matches_source_version(
        entry.version,
        ItemVersion::read(&source.metadata().await?),
        removed_links,
    ) {
        bail!("传输期间源项目发生变化：{}", source_path.display());
    }
    if skipping_hole {
        // Extending with ftruncate can allocate the entire trailing hole on APFS.
        output
            .seek(SeekFrom::Start(copied - 1))
            .await
            .context("无法定位目标文件末尾")?;
        output
            .write_all(&[0])
            .await
            .context("无法设置目标文件大小")?;
    }
    output.flush().await.context("无法完成目标文件写入")
}

async fn create_transfer_directory(item: &Path) -> Result<PathBuf> {
    let parent = item.parent().context("传输路径没有父目录")?;
    loop {
        let sequence = TRANSFER_PATH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let directory = parent.join(format!(
            "{TRANSFER_STAGING_PREFIX}{}-{sequence}",
            std::process::id()
        ));
        match fs::DirBuilder::new().mode(0o700).create(&directory).await {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("无法在 {} 创建临时目录", parent.display()));
            }
        }
    }
}

async fn commit_staged_transfer(
    staging: &Path,
    destination: &Path,
    approved: Option<ItemVersion>,
    backup: &Path,
) -> Result<()> {
    verify_destination(destination, approved).await?;
    if let Some(approved) = approved {
        rename_checked(destination, backup, Some(approved), true)
            .await
            .with_context(|| format!("无法暂存原目标 {}", destination.display()))?;
        let check = entry_version(backup).await;
        if !matches!(check, Ok(Some(current)) if approved.after_relocation(current, backup)) {
            let error =
                anyhow::anyhow!("待覆盖的项目在传输期间发生变化：{}", destination.display());
            return Err(restore_backup(destination, backup, error).await);
        }
    }
    let result = rename_without_replacing(staging, destination)
        .await
        .with_context(|| format!("无法提交已完成的传输到 {}", destination.display()));
    match result {
        Err(error) if approved.is_some() => Err(restore_backup(destination, backup, error).await),
        result => result,
    }
}

async fn restore_backup(destination: &Path, backup: &Path, error: anyhow::Error) -> anyhow::Error {
    match rename_without_replacing(backup, destination).await {
        Ok(()) => error.context("原目标已恢复"),
        Err(restore) => anyhow::anyhow!(
            "{error:#}，无法恢复原目标：{restore}，原目标保存在 {}",
            backup.display()
        ),
    }
}

async fn remove_backup(backup: &Path) -> Result<()> {
    remove_existing(backup)
        .await
        .with_context(|| format!("目标项目已提交，无法清理原目标备份 {}", backup.display()))
}

async fn copy_metadata(
    source: PathBuf,
    destination: PathBuf,
    no_follow: bool,
    destination_is_smb: bool,
) -> Result<Option<u32>> {
    tokio::task::spawn_blocking(move || {
        let result = copy_macos_metadata(&source, &destination, no_follow, destination_is_smb);
        let flags = take_deferred_flags(&destination)?;
        result?;
        Ok(flags)
    })
    .await
    .context("文件元数据复制任务异常终止")?
}

#[cfg(target_os = "macos")]
fn take_deferred_flags(path: &Path) -> Result<Option<u32>> {
    use std::os::macos::fs::MetadataExt as _;

    // These flags block rename or removal. Apply them after the item reaches
    // its final name so a locked source can be copied and staging stays removable.
    const DEFERRED: u32 =
        libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND | 0x0010_0000; // SF_NOUNLINK
    let flags = std::fs::symlink_metadata(path)?.st_flags();
    if flags & DEFERRED == 0 {
        return Ok(None);
    }
    set_file_flags(path, flags & !DEFERRED)?;
    Ok(Some(flags))
}

#[cfg(not(target_os = "macos"))]
fn take_deferred_flags(_path: &Path) -> Result<Option<u32>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
fn set_file_flags(path: &Path, flags: u32) -> Result<()> {
    unsafe extern "C" {
        fn lchflags(path: *const libc::c_char, flags: u32) -> libc::c_int;
    }
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: The path is NUL-terminated and lives through the call.
    if unsafe { lchflags(c_path.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("无法设置文件标记 {}", path.display()));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn set_file_flags(_path: &Path, _flags: u32) -> Result<()> {
    Ok(())
}

async fn finish_metadata(root: &Path, flags: Vec<(PathBuf, u32)>) -> Result<()> {
    if flags.is_empty() {
        return Ok(());
    }
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        for (relative, flags) in flags {
            set_file_flags(&item_path(&root, &relative), flags)?;
        }
        Ok(())
    })
    .await
    .context("文件标记设置任务异常终止")?
}

fn copy_macos_metadata(
    source: &Path,
    destination: &Path,
    no_follow: bool,
    destination_is_smb: bool,
) -> Result<()> {
    const COPYFILE_ACL: u32 = 1 << 0;
    const COPYFILE_STAT: u32 = 1 << 1;
    const COPYFILE_XATTR: u32 = 1 << 2;
    const COPYFILE_METADATA: u32 = COPYFILE_ACL | COPYFILE_STAT | COPYFILE_XATTR;
    const COPYFILE_NOFOLLOW_SRC: u32 = 1 << 18;
    const COPYFILE_NOFOLLOW_DST: u32 = 1 << 19;

    unsafe extern "C" {
        fn copyfile(
            from: *const std::os::raw::c_char,
            to: *const std::os::raw::c_char,
            state: *mut std::ffi::c_void,
            flags: u32,
        ) -> std::os::raw::c_int;
    }

    let source_c = CString::new(source.as_os_str().as_bytes())
        .with_context(|| format!("源路径包含 NUL 字节：{}", source.display()))?;
    let destination_c = CString::new(destination.as_os_str().as_bytes())
        .with_context(|| format!("目标路径包含 NUL 字节：{}", destination.display()))?;
    // SMB servers frequently reject macOS ACLs and extended attributes even
    // though ordinary file writes are fully supported. Preserve basic stat
    // data there and keep the complete macOS metadata path for local volumes.
    let metadata_flags = if destination_is_smb {
        COPYFILE_STAT
    } else {
        COPYFILE_METADATA
    };
    let flags = if no_follow {
        metadata_flags | COPYFILE_NOFOLLOW_SRC | COPYFILE_NOFOLLOW_DST
    } else {
        metadata_flags
    };
    // SAFETY: Both paths are valid, NUL-terminated C strings for the duration
    // of the call. A null state is explicitly supported by macOS copyfile(3).
    let result = unsafe {
        copyfile(
            source_c.as_ptr(),
            destination_c.as_ptr(),
            ptr::null_mut(),
            flags,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if destination_is_smb && is_smb_metadata_capability_error(&error) {
            return Ok(());
        }
        return Err(error).with_context(|| {
            format!(
                "无法复制 {} 的权限和 macOS 元数据到 {}",
                source.display(),
                destination.display()
            )
        });
    }
    Ok(())
}

fn is_smb_metadata_capability_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::InvalidInput
            | std::io::ErrorKind::PermissionDenied
    ) || matches!(error.raw_os_error(), Some(1 | 13 | 22 | 45 | 93 | 102))
}

fn send_progress(
    sender: &Sender<TransferProgress>,
    current_file: &str,
    bytes_done: u64,
    total_bytes: u64,
    started: Instant,
) {
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    // Progress is a snapshot rather than an event log. If the UI has not yet
    // consumed the previous snapshot, replace it so the progress bar follows
    // the actual copy position instead of replaying stale buffered updates.
    let _ = sender.force_send(TransferProgress {
        current_file: current_file.to_string(),
        bytes_done,
        total_bytes,
        speed_bytes_per_second: bytes_done as f64 / elapsed,
    });
}

fn send_scan_progress(sender: &Sender<TransferProgress>, scanned_items: usize) {
    send_preparation_progress(sender, format!("正在扫描 {scanned_items} 个项目"));
}

fn send_preparation_progress(sender: &Sender<TransferProgress>, current_file: String) {
    let _ = sender.force_send(TransferProgress {
        current_file,
        bytes_done: 0,
        total_bytes: 0,
        speed_bytes_per_second: 0.0,
    });
}

async fn available_path(path: &Path) -> Result<PathBuf> {
    available_path_with_reserved(path, &HashSet::new()).await
}

async fn available_path_with_reserved(
    path: &Path,
    reserved_destinations: &HashSet<PathBuf>,
) -> Result<PathBuf> {
    if !reserved_destinations.contains(path) && entry_version(path).await?.is_none() {
        return Ok(path.to_path_buf());
    }

    let parent = path.parent().context("目标路径没有父目录")?;
    let mut stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("副本")
        .to_owned();
    let extension = path.extension().and_then(|extension| extension.to_str());

    for index in 1.. {
        loop {
            let name = match extension {
                Some(extension) => format!("{stem} ({index}).{extension}"),
                None => format!("{stem} ({index})"),
            };
            let candidate = parent.join(name);
            if reserved_destinations.contains(&candidate) {
                break;
            }
            match entry_version(&candidate).await {
                Ok(None) => return Ok(candidate),
                Ok(Some(_)) => break,
                Err(error)
                    if error.raw_os_error() == Some(libc::ENAMETOOLONG) && stem.pop().is_some() => {
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    unreachable!()
}

#[cfg(target_os = "macos")]
fn native_trash_context() -> trash::TrashContext {
    use trash::macos::{DeleteMethod, TrashContextExtMacos as _};

    let mut context = trash::TrashContext::default();
    context.set_delete_method(DeleteMethod::NsFileManager);
    context
}

fn move_paths_to_trash(paths: &[PathBuf]) -> Result<()> {
    #[cfg(target_os = "macos")]
    let result = native_trash_context().delete_all(paths);
    #[cfg(not(target_os = "macos"))]
    let result = trash::delete_all(paths);

    result.context("无法将所选项目移到废纸篓")
}

async fn remove_existing(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("无法读取待删除项目 {}", path.display()));
        }
    };
    if metadata.is_dir() {
        fs::remove_dir_all(path).await?;
    } else {
        fs::remove_file(path).await?;
    }
    Ok(())
}

pub(crate) fn validate_file_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("名称不能为空");
    }
    if name.contains('/') || name == "." || name == ".." {
        bail!("名称不能包含 “/”，也不能是 “.” 或 “..”");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ConflictPolicy, FAT_MAX_FILE_SIZE, SCAN_PROGRESS_INTERVAL, TransferControl, TransferMode,
        available_path, begin_file_mutation, build_plan, commit_staged_transfer, execute_transfer,
        execute_transfer_controlled, find_destination_conflicts, is_transfer_cancelled,
        rename_path, send_progress,
    };
    #[cfg(target_os = "macos")]
    use super::{TransferSleepAssertion, native_trash_context, rename_without_replacing};
    use std::{
        fs,
        io::{Read as _, Seek as _, SeekFrom, Write as _},
        os::unix::{
            fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _, symlink},
            net::UnixListener,
        },
        path::PathBuf,
        process::Command,
        time::{Duration, Instant},
    };

    #[cfg(target_os = "macos")]
    #[test]
    fn transfer_sleep_assertion_can_be_acquired_and_released() {
        drop(TransferSleepAssertion::begin());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_trash_uses_native_file_manager() {
        use trash::macos::{DeleteMethod, TrashContextExtMacos as _};

        assert!(matches!(
            native_trash_context().delete_method(),
            DeleteMethod::NsFileManager
        ));
    }

    #[test]
    fn progress_channel_keeps_the_latest_snapshot() {
        let (sender, receiver) = async_channel::bounded(1);
        let started = Instant::now();

        send_progress(&sender, "old.txt", 25, 100, started);
        send_progress(&sender, "latest.txt", 75, 100, started);

        let progress = receiver.try_recv().expect("latest progress snapshot");
        assert_eq!(progress.current_file, "latest.txt");
        assert_eq!(progress.bytes_done, 75);
        assert_eq!(progress.total_bytes, 100);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn large_plan_reports_scanning_progress() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let source = source_directory.path().join("many-files");
        fs::create_dir(&source).expect("create source folder");
        for index in 0..=SCAN_PROGRESS_INTERVAL {
            fs::write(source.join(format!("{index}.txt")), []).expect("write source file");
        }
        let (progress, receiver) = async_channel::bounded(1);
        let mut scanned_items = 0;

        let plan = build_plan(
            source,
            false,
            &TransferControl::default(),
            &progress,
            &mut scanned_items,
        )
        .await
        .expect("build transfer plan");

        assert_eq!(plan.entries.len(), SCAN_PROGRESS_INTERVAL + 2);
        assert_eq!(scanned_items, plan.entries.len());
        assert_eq!(
            receiver.try_recv().expect("scan progress").current_file,
            format!("正在扫描 {scanned_items} 个项目")
        );
    }

    #[tokio::test]
    async fn fat_plan_rejects_a_nested_file_at_four_gib() {
        let source = tempfile::tempdir().expect("source directory");
        let mut large_file =
            fs::File::create(source.path().join("large.bin")).expect("create source");
        let (progress, _receiver) = async_channel::bounded(1);
        let control = TransferControl::default();

        large_file
            .seek(SeekFrom::Start(FAT_MAX_FILE_SIZE - 1))
            .expect("seek to FAT size limit");
        large_file.write_all(&[0]).expect("size at limit");
        let plan = build_plan(source.path().to_owned(), true, &control, &progress, &mut 0)
            .await
            .expect("allow maximum FAT file size");
        assert_eq!(plan.total_bytes, FAT_MAX_FILE_SIZE);

        large_file.write_all(&[0]).expect("size above limit");
        let result = build_plan(source.path().to_owned(), true, &control, &progress, &mut 0).await;
        let error = result.err().expect("reject above the FAT file size limit");
        assert!(error.to_string().contains("FAT"));
        assert!(error.to_string().contains("large.bin"));
    }

    #[tokio::test]
    async fn many_empty_files_finish_without_stalling() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("many-empty-files");
        fs::create_dir(&source).expect("create source folder");
        for index in 0..=SCAN_PROGRESS_INTERVAL {
            fs::write(source.join(format!("{index}.txt")), []).expect("write source file");
        }
        let (progress, _receiver) = async_channel::bounded(1);

        let destinations = tokio::time::timeout(
            Duration::from_secs(10),
            execute_transfer(
                vec![source],
                destination_directory.path().to_path_buf(),
                TransferMode::Copy,
                ConflictPolicy::AutoRename,
                progress,
            ),
        )
        .await
        .expect("many-file transfer timed out")
        .expect("copy many files");

        assert_eq!(
            fs::read_dir(&destinations[0])
                .expect("read copied directory")
                .count(),
            SCAN_PROGRESS_INTERVAL + 1
        );
    }

    #[tokio::test]
    async fn copy_on_apfs_preserves_sparse_file_contents_and_allocation() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("disk-image.bin");
        let mut file = fs::File::create(&source).expect("create sparse source");
        let middle = 32 * 1024 * 1024;
        let size = 64 * 1024 * 1024 + 17;
        file.write_all(b"start").expect("write beginning");
        file.seek(SeekFrom::Start(middle)).expect("skip first hole");
        file.write_all(b"middle").expect("write after first hole");
        file.seek(SeekFrom::Start(size - 1))
            .expect("skip trailing hole");
        file.write_all(&[0]).expect("size sparse source");
        drop(file);
        let (progress, receiver) = async_channel::bounded(1);

        let destinations = execute_transfer(
            vec![source.clone()],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("copy sparse file");

        let mut destination = fs::File::open(&destinations[0]).expect("open copied file");
        let metadata = destination.metadata().expect("destination metadata");
        assert_eq!(metadata.len(), size);
        assert!(metadata.blocks() * 512 < size / 2);
        for (offset, expected) in [(0, b"start\0"), (middle, b"middle"), (size - 6, &[0; 6])] {
            let mut bytes = [0; 6];
            destination
                .seek(SeekFrom::Start(offset))
                .expect("seek in copy");
            destination
                .read_exact(&mut bytes)
                .expect("read copied bytes");
            assert_eq!(&bytes, expected);
        }
        let snapshot = receiver.try_recv().expect("final progress snapshot");
        assert_eq!(snapshot.bytes_done, size);
        assert_eq!(snapshot.total_bytes, size);
    }

    #[tokio::test]
    async fn paused_transfer_waits_until_it_is_resumed() {
        let control = TransferControl::default();
        control.pause();
        let checkpoint_control = control.clone();
        let checkpoint = tokio::spawn(async move { checkpoint_control.checkpoint().await });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!checkpoint.is_finished());

        control.resume();
        tokio::time::timeout(Duration::from_secs(1), checkpoint)
            .await
            .expect("resume wakes paused transfer")
            .expect("checkpoint task")
            .expect("checkpoint succeeds");
    }

    #[tokio::test]
    async fn stopped_transfer_keeps_source_and_does_not_create_destination() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("large.bin");
        fs::write(&source, b"source remains intact").expect("write source");
        let control = TransferControl::default();
        control.cancel();
        let (progress, _receiver) = async_channel::bounded(1);

        let error = execute_transfer_controlled(
            vec![source.clone()],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
            control,
        )
        .await
        .expect_err("cancelled transfer");

        assert!(is_transfer_cancelled(&error));
        assert!(source.exists());
        assert!(!destination_directory.path().join("large.bin").exists());
    }

    #[tokio::test]
    async fn stopping_an_active_copy_removes_its_hidden_staging_file() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("large.bin");
        let source_file = fs::File::create(&source).expect("create source");
        source_file.set_len(16 * 1024 * 1024).expect("size source");
        let control = TransferControl::default();
        let task_control = control.clone();
        let (progress, receiver) = async_channel::bounded(1);
        let destination = destination_directory.path().to_path_buf();
        let transfer = tokio::spawn(async move {
            execute_transfer_controlled(
                vec![source],
                destination,
                TransferMode::Copy,
                ConflictPolicy::AutoRename,
                progress,
                task_control,
            )
            .await
        });

        loop {
            let snapshot = receiver.recv().await.expect("copy progress");
            if snapshot.bytes_done > 0 {
                break;
            }
        }
        control.pause();
        tokio::time::sleep(Duration::from_millis(20)).await;
        control.cancel();

        let error = transfer
            .await
            .expect("transfer task")
            .expect_err("stopped active copy");
        assert!(is_transfer_cancelled(&error));
        assert!(!destination_directory.path().join("large.bin").exists());
        assert!(
            fs::read_dir(destination_directory.path())
                .expect("read destination")
                .all(|entry| !entry
                    .expect("destination entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".flowfile-transfer-"))
        );
    }

    #[tokio::test]
    async fn copy_uses_numbered_name_when_destination_exists() {
        let directory = tempfile::tempdir().expect("temp directory");
        let source = directory.path().join("notes.txt");
        fs::write(&source, b"flowfile").expect("write source");
        let (progress, _receiver) = async_channel::bounded(8);

        let destinations = execute_transfer(
            vec![source],
            directory.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("copy file");

        assert_eq!(
            destinations[0].file_name().unwrap().to_string_lossy(),
            "notes (1).txt"
        );
        assert_eq!(fs::read(&destinations[0]).unwrap(), b"flowfile");
    }

    #[tokio::test]
    async fn conflict_check_reports_existing_destination_before_transfer() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("notes.txt");
        let destination = destination_directory.path().join("notes.txt");
        fs::write(&source, b"new").expect("write source");
        fs::write(&destination, b"old").expect("write destination");

        let conflicts = find_destination_conflicts(
            vec![source],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
        )
        .await
        .expect("check conflicts");

        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].path,
            fs::canonicalize(destination).expect("canonical destination")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_rename_reservation_never_replaces_a_dangling_link() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("source.txt");
        let target = directory.path().join("target.txt");
        fs::write(&source, b"new").expect("write source");
        symlink("missing", &target).expect("create dangling link");

        assert!(super::rename_over_reservation(&source, &target, None).is_err());
        assert_eq!(fs::read_link(&target).unwrap(), PathBuf::from("missing"));
        fs::remove_file(&target).expect("remove link");
        super::rename_over_reservation(&source, &target, None).expect("publish to vacant name");
        assert_eq!(fs::read(target).unwrap(), b"new");
    }

    #[tokio::test]
    async fn abort_policy_never_silently_renames_a_late_conflict() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("notes.txt");
        let destination = destination_directory.path().join("notes.txt");
        fs::write(&source, b"new").expect("write source");
        fs::write(&destination, b"old").expect("write destination");
        let (progress, _receiver) = async_channel::bounded(8);

        execute_transfer(
            vec![source.clone()],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::Abort,
            progress,
        )
        .await
        .expect_err("late conflict must stop transfer");

        assert_eq!(fs::read(source).unwrap(), b"new");
        assert_eq!(fs::read(destination).unwrap(), b"old");
        assert!(!destination_directory.path().join("notes (1).txt").exists());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn same_volume_fast_move_never_replaces_an_existing_destination() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("notes.txt");
        let destination = destination_directory.path().join("notes.txt");
        fs::write(&source, b"new").expect("write source");
        fs::write(&destination, b"old").expect("write destination");

        assert!(
            rename_without_replacing(&source, &destination)
                .await
                .is_err()
        );
        assert_eq!(fs::read(source).unwrap(), b"new");
        assert_eq!(fs::read(destination).unwrap(), b"old");
    }

    #[tokio::test]
    async fn failed_overwrite_commit_restores_original_destination() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let destination = directory.path().join("notes.txt");
        let missing_staging = directory.path().join("missing-staging.txt");
        fs::write(&destination, b"old contents").expect("write destination");

        let approved = super::entry_version(&destination)
            .await
            .expect("read original destination");
        let backup = directory.path().join(".flowfile-transfer-backup");
        let error = commit_staged_transfer(&missing_staging, &destination, approved, &backup)
            .await
            .expect_err("missing staging must fail commit");

        assert!(error.to_string().contains("原目标已恢复"));
        assert_eq!(fs::read(destination).unwrap(), b"old contents");
        assert!(
            fs::read_dir(directory.path())
                .expect("read destination directory")
                .all(|entry| !entry
                    .expect("destination entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".flowfile-transfer-"))
        );
    }

    #[tokio::test]
    async fn move_removes_source_and_keeps_contents() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("project");
        fs::create_dir(&source).expect("create source folder");
        fs::write(source.join("README.md"), b"hello").expect("write source file");
        let (progress, _receiver) = async_channel::bounded(8);

        let destinations = execute_transfer(
            vec![source.clone()],
            destination_directory.path().to_path_buf(),
            TransferMode::Move,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("move folder");

        assert!(!source.exists());
        assert_eq!(
            fs::read(destinations[0].join("README.md")).unwrap(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn same_volume_move_does_not_scan_live_unix_sockets() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("project");
        let destination_directory = directory.path().join("destination");
        fs::create_dir(&source).expect("create source folder");
        fs::create_dir(&destination_directory).expect("create destination folder");
        fs::write(source.join("README.md"), b"hello").expect("write source file");
        let socket = source.join("fsmonitor--daemon.ipc");
        let _listener = UnixListener::bind(&socket).expect("create live unix socket");
        let (progress, _receiver) = async_channel::bounded(8);

        let destinations = execute_transfer(
            vec![source.clone()],
            destination_directory,
            TransferMode::Move,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("move folder containing unix socket");

        assert!(!source.exists());
        assert_eq!(
            fs::read(destinations[0].join("README.md")).unwrap(),
            b"hello"
        );
        assert!(
            fs::symlink_metadata(destinations[0].join("fsmonitor--daemon.ipc"))
                .expect("read moved socket")
                .file_type()
                .is_socket()
        );
    }

    #[tokio::test]
    async fn batch_move_places_every_source_in_the_destination() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let first = source_directory.path().join("first.txt");
        let second = source_directory.path().join("second.txt");
        fs::write(&first, b"first").expect("write first source");
        fs::write(&second, b"second").expect("write second source");
        let (progress, _receiver) = async_channel::bounded(8);

        let destinations = execute_transfer(
            vec![first.clone(), second.clone()],
            destination_directory.path().to_path_buf(),
            TransferMode::Move,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("move batch");

        assert!(!first.exists());
        assert!(!second.exists());
        assert_eq!(destinations.len(), 2);
        assert_eq!(fs::read(&destinations[0]).unwrap(), b"first");
        assert_eq!(fs::read(&destinations[1]).unwrap(), b"second");
    }

    #[tokio::test]
    async fn available_path_preserves_extension() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("archive.tar.gz");
        fs::write(&path, b"one").expect("write file");

        let candidate = available_path(&path).await.expect("available name");

        assert_eq!(
            candidate.file_name().unwrap().to_string_lossy(),
            "archive.tar (1).gz"
        );
    }

    #[tokio::test]
    async fn batch_copy_reserves_names_before_transfer_starts() {
        let first = tempfile::tempdir().expect("first source");
        let second = tempfile::tempdir().expect("second source");
        let destination = tempfile::tempdir().expect("destination");
        let first_file = first.path().join("same.txt");
        let second_file = second.path().join("same.txt");
        fs::write(&first_file, b"first").expect("write first");
        fs::write(&second_file, b"second").expect("write second");
        let (progress, _receiver) = async_channel::bounded(8);

        let destinations = execute_transfer(
            vec![first_file, second_file],
            destination.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("copy batch");

        assert_ne!(destinations[0], destinations[1]);
        assert!(destinations.iter().all(|path| path.exists()));
    }

    #[tokio::test]
    async fn overwrite_commits_complete_contents_without_leaving_staging_files() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("notes.txt");
        let destination = destination_directory.path().join("notes.txt");
        fs::write(&source, b"new complete contents").expect("write source");
        fs::write(&destination, b"old contents").expect("write destination");
        let (progress, _receiver) = async_channel::bounded(8);
        let conflicts = find_destination_conflicts(
            vec![source.clone()],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
        )
        .await
        .expect("check conflicts");

        execute_transfer(
            vec![source],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::Overwrite(conflicts),
            progress,
        )
        .await
        .expect("overwrite destination");

        assert_eq!(fs::read(destination).unwrap(), b"new complete contents");
        assert!(
            fs::read_dir(destination_directory.path())
                .expect("read destination")
                .all(|entry| !entry
                    .expect("destination entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".flowfile-transfer-"))
        );
    }

    #[tokio::test]
    async fn copy_accepts_a_long_name_and_preserves_an_unapproved_dangling_link() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("target");
        fs::create_dir(&target).expect("create target");
        let name = format!("{}.bin", "a".repeat(251));
        let source = directory.path().join(&name);
        fs::write(&source, b"source contents").expect("write source");
        let (progress, _receiver) = async_channel::bounded(1);

        execute_transfer(
            vec![source.clone()],
            target.clone(),
            TransferMode::Copy,
            ConflictPolicy::Abort,
            progress.clone(),
        )
        .await
        .expect("copy long name");
        assert_eq!(fs::read(target.join(&name)).unwrap(), b"source contents");
        let copies = execute_transfer(
            vec![source.clone()],
            target.clone(),
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress.clone(),
        )
        .await
        .expect("choose an available name within the filesystem limit");
        assert_eq!(fs::read(&copies[0]).unwrap(), b"source contents");
        fs::remove_file(target.join(&name)).expect("remove copied file");
        symlink("missing", target.join(&name)).expect("create dangling link");
        let conflicts =
            find_destination_conflicts(vec![source.clone()], target.clone(), TransferMode::Copy)
                .await
                .expect("check conflicts");
        assert_eq!(conflicts.len(), 1);
        execute_transfer(
            vec![source],
            target.clone(),
            TransferMode::Copy,
            ConflictPolicy::Abort,
            progress,
        )
        .await
        .expect_err("abort preserves the existing symlink");
        assert_eq!(
            fs::read_link(target.join(name)).unwrap(),
            PathBuf::from("missing")
        );
    }

    #[tokio::test]
    async fn overwrite_rejects_a_target_created_after_confirmation() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("target");
        fs::create_dir(&target).expect("create target");
        let source = directory.path().join("notes.txt");
        let destination = target.join("notes.txt");
        fs::write(&source, b"source contents").expect("write source");
        let conflicts =
            find_destination_conflicts(vec![source.clone()], target.clone(), TransferMode::Copy)
                .await
                .expect("check conflicts");
        assert!(conflicts.is_empty());
        fs::write(&destination, b"late target").expect("create late target");
        let (progress, _receiver) = async_channel::bounded(1);

        execute_transfer(
            vec![source],
            target,
            TransferMode::Copy,
            ConflictPolicy::Overwrite(conflicts),
            progress,
        )
        .await
        .expect_err("a late conflict requires confirmation");
        assert_eq!(fs::read(destination).unwrap(), b"late target");
    }

    #[tokio::test]
    async fn copied_hard_links_keep_the_same_inode_across_selected_roots() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("target");
        fs::create_dir(&target).expect("create target");
        let first = directory.path().join("first.txt");
        let second = directory.path().join("second.txt");
        fs::write(&first, b"shared contents").expect("write source");
        fs::hard_link(&first, &second).expect("create hard link");
        let (progress, _receiver) = async_channel::bounded(1);

        let paths = execute_transfer(
            vec![first, second],
            target,
            TransferMode::Copy,
            ConflictPolicy::Abort,
            progress,
        )
        .await
        .expect("copy linked files");
        assert_eq!(
            fs::metadata(&paths[0]).unwrap().ino(),
            fs::metadata(&paths[1]).unwrap().ino()
        );
        assert_eq!(fs::read(&paths[1]).unwrap(), b"shared contents");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn copy_applies_the_locked_flag_after_publishing_the_file() {
        use std::os::macos::fs::MetadataExt as _;

        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("target");
        fs::create_dir(&target).expect("create target");
        let source = directory.path().join("locked.txt");
        fs::write(&source, b"locked contents").expect("write source");
        super::set_file_flags(&source, libc::UF_IMMUTABLE).expect("lock source");
        let (progress, _receiver) = async_channel::bounded(1);

        let result = execute_transfer(
            vec![source.clone()],
            target.clone(),
            TransferMode::Copy,
            ConflictPolicy::Abort,
            progress,
        )
        .await;
        super::set_file_flags(&source, 0).expect("unlock test source");
        let copied = target.join("locked.txt");
        let flags = fs::symlink_metadata(&copied).map(|metadata| metadata.st_flags());
        for entry in walkdir::WalkDir::new(&target)
            .contents_first(true)
            .into_iter()
            .flatten()
        {
            if let Ok(metadata) = fs::symlink_metadata(entry.path())
                && metadata.st_flags() & libc::UF_IMMUTABLE != 0
            {
                super::set_file_flags(entry.path(), 0).expect("unlock test copy");
            }
        }
        result.expect("copy locked file");
        assert_ne!(flags.unwrap() & libc::UF_IMMUTABLE, 0);
        assert_eq!(fs::read(copied).unwrap(), b"locked contents");
        assert_eq!(fs::read_dir(target).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn truncating_an_active_copy_never_publishes_a_shorter_file() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("target");
        fs::create_dir(&target).expect("create target");
        let source = directory.path().join("active.bin");
        let mut input = fs::File::create(&source).expect("create source");
        input
            .seek(SeekFrom::Start(128 * 1024 * 1024 - 1))
            .expect("seek in source");
        input.write_all(&[1]).expect("make sparse source");
        let (progress, receiver) = async_channel::bounded(1);
        let control = TransferControl::default();
        let transfer = tokio::spawn(execute_transfer_controlled(
            vec![source],
            target.clone(),
            TransferMode::Copy,
            ConflictPolicy::Abort,
            progress,
            control.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let update = receiver.recv().await.expect("copy progress");
                if update.bytes_done > 0 {
                    control.pause();
                    break;
                }
            }
        })
        .await
        .expect("start streaming before modification");
        input
            .set_len(8)
            .expect("truncate source from another handle");
        control.resume();

        let result = tokio::time::timeout(Duration::from_secs(5), transfer)
            .await
            .expect("finish altered copy")
            .expect("transfer task");
        assert!(result.is_err());
        assert_eq!(fs::read_dir(target).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn canonical_paths_prevent_copying_a_folder_into_itself() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("project");
        let destination = source.join("nested");
        fs::create_dir_all(&destination).expect("create nested destination");
        fs::write(source.join("README.md"), b"hello").expect("write source file");
        let aliased_source = source.join("..").join("project");
        let (progress, _receiver) = async_channel::bounded(8);

        let error = execute_transfer(
            vec![aliased_source],
            destination,
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect_err("self-descendant copy must fail");

        assert!(error.to_string().contains("自身内部"));
    }

    #[tokio::test]
    async fn copy_preserves_executable_permissions_and_extended_attributes() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("run.sh");
        fs::write(&source, b"#!/bin/sh\necho ready\n").expect("write executable");
        let mut permissions = fs::metadata(&source)
            .expect("source metadata")
            .permissions();
        permissions.set_mode(0o751);
        fs::set_permissions(&source, permissions).expect("set executable permissions");
        let attribute = "com.flowfile.transfer-test";
        let status = Command::new("/usr/bin/xattr")
            .args(["-w", attribute, "preserved"])
            .arg(&source)
            .status()
            .expect("set extended attribute");
        assert!(status.success());
        let (progress, _receiver) = async_channel::bounded(8);

        let destinations = execute_transfer(
            vec![source],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("copy executable");

        let copied = &destinations[0];
        assert_eq!(
            fs::metadata(copied)
                .expect("copied metadata")
                .permissions()
                .mode()
                & 0o777,
            0o751
        );
        let output = Command::new("/usr/bin/xattr")
            .args(["-p", attribute])
            .arg(copied)
            .output()
            .expect("read copied extended attribute");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "preserved");
    }

    #[tokio::test]
    async fn copy_preserves_symlinks_without_following_cycles() {
        let source_directory = tempfile::tempdir().expect("source directory");
        let destination_directory = tempfile::tempdir().expect("destination directory");
        let source = source_directory.path().join("project");
        fs::create_dir(&source).expect("create project");
        fs::write(source.join("README.md"), b"hello").expect("write project file");
        symlink(".", source.join("loop")).expect("create cyclic symlink");
        let mut permissions = fs::metadata(&source)
            .expect("source directory metadata")
            .permissions();
        permissions.set_mode(0o750);
        fs::set_permissions(&source, permissions).expect("set directory permissions");
        let (progress, _receiver) = async_channel::bounded(8);

        let destinations = execute_transfer(
            vec![source],
            destination_directory.path().to_path_buf(),
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await
        .expect("copy project with cyclic symlink");

        let copied_link = destinations[0].join("loop");
        let metadata = fs::symlink_metadata(&copied_link).expect("copied link metadata");
        assert!(metadata.file_type().is_symlink());
        assert_eq!(
            fs::read_link(copied_link).expect("read copied link"),
            std::path::Path::new(".")
        );
        assert_eq!(
            fs::metadata(&destinations[0])
                .expect("copied directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
    }

    #[tokio::test]
    async fn regular_files_can_be_renamed() {
        let directory = tempfile::tempdir().expect("temp directory");
        let source = directory.path().join("before.txt");
        fs::write(&source, b"flowfile").expect("write source");

        let destination = rename_path(source.clone(), "after.txt".to_string())
            .await
            .expect("rename file");

        assert!(!source.exists());
        assert_eq!(fs::read(destination).unwrap(), b"flowfile");
    }

    #[tokio::test]
    async fn folders_can_be_renamed() {
        let directory = tempfile::tempdir().expect("temp directory");
        let source = directory.path().join("before");
        fs::create_dir(&source).expect("create source folder");
        fs::write(source.join("inside.txt"), b"flowfile").expect("write nested file");

        let destination = rename_path(source.clone(), "after".to_string())
            .await
            .expect("rename folder");

        assert!(!source.exists());
        assert_eq!(
            fs::read(destination.join("inside.txt")).unwrap(),
            b"flowfile"
        );
    }

    #[tokio::test]
    async fn unrelated_file_can_be_renamed_during_a_transfer() {
        let directory = tempfile::tempdir().expect("temp directory");
        let source = directory.path().join("large-source.bin");
        let transfer_destination = directory.path().join("large-source (1).bin");
        let unrelated = directory.path().join("notes.txt");
        fs::write(&source, b"copying").expect("write transfer source");
        fs::write(&unrelated, b"editable").expect("write unrelated file");
        let _transfer_guard = begin_file_mutation(vec![source, transfer_destination])
            .expect("reserve transfer paths");

        let renamed = rename_path(unrelated, "renamed.txt".to_string())
            .await
            .expect("rename unrelated file during transfer");

        assert_eq!(fs::read(renamed).unwrap(), b"editable");
    }

    #[tokio::test]
    async fn file_used_by_a_transfer_remains_protected() {
        let directory = tempfile::tempdir().expect("temp directory");
        let source = directory.path().join("source.bin");
        fs::write(&source, b"copying").expect("write transfer source");
        let _transfer_guard =
            begin_file_mutation(vec![source.clone()]).expect("reserve transfer source");

        let error = rename_path(source, "renamed.bin".to_string())
            .await
            .expect_err("renaming the active source must be rejected");

        assert!(error.to_string().contains("正在被另一个文件操作使用"));
    }

    #[tokio::test]
    #[ignore = "requires FLOWFILE_TEST_NAS_PATH to name a mounted writable NAS folder"]
    async fn live_nas_copy_probe() {
        let destination = std::env::var_os("FLOWFILE_TEST_NAS_PATH")
            .map(PathBuf::from)
            .expect("FLOWFILE_TEST_NAS_PATH");
        let source_directory = tempfile::tempdir().expect("source directory");
        let source = source_directory.path().join(format!(
            "flowfile-live-nas-probe-{}.txt",
            std::process::id()
        ));
        fs::write(&source, b"FlowFile live NAS transfer probe\n").expect("write source");
        let (progress, _receiver) = async_channel::bounded(1);

        let result = execute_transfer(
            vec![source],
            destination,
            TransferMode::Copy,
            ConflictPolicy::AutoRename,
            progress,
        )
        .await;

        match result {
            Ok(paths) => {
                for path in paths {
                    fs::remove_file(path).expect("remove live NAS probe");
                }
            }
            Err(error) => panic!("live NAS transfer failed: {error:#}"),
        }
    }
}
