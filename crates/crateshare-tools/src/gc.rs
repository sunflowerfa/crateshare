//! `cargo crateshare gc`: cleans the store.
//!
//! Removing an entry never touches the outputs of a checkout, which are
//! copies: it only keeps other checkouts from restoring it.
//!
//! Builds that share units register their build directory, with the entries
//! it uses and those it used before its last change, when they end, and mark
//! the entries they restore, and when they start the entries their build
//! directory uses, as used. The entries of the build directories in use are
//! kept, with those they used before their last change and before the run
//! of changes they are in: those that exist and built in the last week, or
//! within `crateshare.max-idle` when that is shorter (they are emptied after
//! it), and those whose state cannot be told (a volume that is not mounted, an error
//! reading it) for a month. So are the entries stored or restored in the last ten minutes,
//! which builds running now may be restoring (removing one a build stored
//! and has not registered yet only keeps other checkouts from restoring
//! it). The entries a build directory stopped using (neither used nor
//! previous any more) and no other uses are removed once it registered,
//! recent or not, when it stopped using them within an hour of their build,
//! or only it could restore them: the versions edits went through. A build
//! that stopped using entries starts a `gc` for them, at most once in five
//! minutes; one restored since is kept. The directory of a unit left without
//! entries is removed once nothing changed in it for an hour. The entries only build directories that are gone used are removed
//! at once, as are those no build directory uses and nothing used for a
//! month, and those no build directory uses that only the checkout that
//! built them can restore. The other entries no build directory uses are
//! kept, for switching back to a branch built before, up to a size
//! (`crateshare.max-unused`, by default an eighth of what the build
//! directories use and at least 256 MiB): above it, programs go first, being
//! quick to link again and large, then the least recently used. Above the size limit
//! (`crateshare.max-size`, or `--max`), the other entries are removed,
//! programs first, then the least recently used; when the entries kept alone are above it, nothing of
//! theirs is removed. A build directory that has not built for longer than
//! `crateshare.max-idle` (a month by default) is emptied of what Cargo built
//! in it, see [`crate::builds`]. When a registration cannot be read, nothing is
//! removed. Stores of older formats, which this version never reads, are
//! removed by the hourly cleaning once nothing wrote to them for a day (an
//! older version still installed somewhere keeps writing to its own), and
//! at once with `--old-formats`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crateshare_store::{CheckoutUse, Entry, Store};

use crate::{Result, remove_tree, size};

const HOUR: u64 = 60 * 60;
pub(crate) const DAY: u64 = 24 * HOUR;
/// How long a build directory that does not build stays in use, at most: see
/// [`in_use_for`].
const IN_USE_FOR: u64 = 7 * DAY;
/// How long a build directory whose state cannot be told stays in use.
const UNKNOWN_KEPT_FOR: u64 = 30 * DAY;
/// How long an entry no build directory uses is kept.
const UNUSED_KEPT_FOR: u64 = 30 * DAY;
/// How long an entry stored or restored is never removed: builds may be
/// restoring it.
const RECENT: u64 = 10 * 60;
/// The least of what the entries no build directory uses may take.
const SPARE_FLOOR: u64 = 256 << 20;
/// Default store size cap when `crateshare.max-size` is not configured.
pub(crate) const DEFAULT_MAX_SIZE: u64 = 50 << 30;
/// How long a build directory may go without building before `gc` empties it
/// of what Cargo built, when `crateshare.max-idle` is not configured: by then
/// the cleaning of its units has removed them all but those of private
/// profiles and what was put at the top.
pub(crate) const DEFAULT_MAX_IDLE: u64 = 30 * DAY;
/// Upper bound on the free-disk threshold below which emergency eviction kicks
/// in (`min(5% of volume, 20 GiB)`).
const LOW_DISK_FLOOR: u64 = 20 << 30;
/// Under low-disk pressure, entries used by checkouts built within this window
/// stay protected; older entries are evicted LRU to prevent a full disk from
/// failing builds.
const LOW_DISK_KEEP_FOR: u64 = 6 * HOUR;
/// Entries a build directory stopped using within this time of their build
/// were versions edits went through.
const REPLACED_SOON: u64 = HOUR;
/// Left in the store by a build that stopped using entries, or by a `gc`
/// that found another running: the one running cleans the store again once
/// done.
pub(crate) const GC_AGAIN: &str = "gc-again";
/// Left by a `gc` of the store and the build directories that found another
/// running: the one running does it once done.
pub(crate) const GC_FULL: &str = "gc-full";
/// The most cleanings one `gc` does in a row, asked again meanwhile.
const MAX_ROUNDS: usize = 5;
/// How long a store of an older format stays after anything last wrote to
/// it: an older version still in use writes to it with every build.
const OLD_FORMAT_KEPT_FOR: u64 = DAY;
/// What a store of an older format is renamed to before it is removed, so
/// that what an interrupted removal leaves is still known for one.
const OLD_FORMAT_GONE: &str = ".crateshare-gone-v";

/// An entry of the store.
pub struct EntryInfo {
    /// Relative to the store's root, as [`CheckoutUse`] lists it.
    pub rel: String,
    pub bytes: u64,
    /// When it was last stored or restored, in seconds since the Unix epoch.
    pub used_at: u64,
    /// When it was built, in seconds since the Unix epoch.
    pub built_at: u64,
    /// Whether it holds a program, quick to link again.
    pub program: bool,
    /// Whether only the checkout that built it can restore it.
    pub bound: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckoutState {
    /// Exists and built recently.
    InUse,
    /// Exists, but has not built for a while.
    Idle,
    /// Removed from a volume that is mounted.
    Gone,
    /// Cannot be told: on a volume that is not mounted, or unreadable.
    Unknown,
}

pub struct CheckoutInfo {
    pub file: PathBuf,
    pub used: CheckoutUse,
    pub state: CheckoutState,
}

/// Configured limit for `crateshare.max-size` or `--max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxSize {
    /// Use [`DEFAULT_MAX_SIZE`] (50 GiB).
    Default,
    /// Disable the total size cap (`"none"` or `"unlimited"`).
    Unlimited,
    /// Explicit size cap in bytes.
    Bytes(u64),
}

impl MaxSize {
    pub fn into_limit(self) -> Option<u64> {
        match self {
            MaxSize::Default => Some(DEFAULT_MAX_SIZE),
            MaxSize::Unlimited => None,
            MaxSize::Bytes(n) => Some(n),
        }
    }
}

/// Available and total capacity of the volume holding the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskSpace {
    pub free: u64,
    pub total: u64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Entries only build directories that are gone used, relative to the
    /// store's root.
    pub remove_gone: Vec<String>,
    /// Other entries to remove: unused for long, or above the limit.
    pub remove_other: Vec<String>,
    /// Entries build directories stopped using soon after their build, with
    /// when: removed unless restored since.
    pub remove_replaced: Vec<(String, u64)>,
    /// Registrations of build directories that are gone.
    pub forget: Vec<PathBuf>,
    pub removed_bytes: u64,
    pub kept_bytes: u64,
    /// What the entries no build directory uses may take.
    pub spare: u64,
    /// The bytes of the entries kept, when they alone are above the limit.
    pub over_limit: Option<u64>,
    /// Whether emergency low-disk eviction was triggered.
    pub low_disk: bool,
    /// Target free-space threshold (`min(5% of volume, 20 GiB)`) when
    /// `low_disk` is set.
    pub low_disk_threshold: Option<u64>,
    /// Additional LRU candidates (remaining unprotected entries, then entries
    /// whose checkouts have been idle for over 6 hours) to evict until actual
    /// volume free space (`statvfs`) reaches `low_disk_threshold`.
    pub remove_low_disk: Vec<String>,
}

/// What to remove at `now`, see the module documentation; `spare` is
/// `crateshare.max-unused`.
#[cfg(test)]
pub fn plan(
    entries: &[EntryInfo],
    checkouts: &[CheckoutInfo],
    max: Option<u64>,
    spare: Option<u64>,
    now: u64,
) -> Plan {
    plan_with_disk(entries, checkouts, max, spare, now, None)
}

/// Like [`plan`], also applying emergency LRU eviction when the volume holding
/// the store has less than `min(5%, 20 GiB)` free space.
pub fn plan_with_disk(
    entries: &[EntryInfo],
    checkouts: &[CheckoutInfo],
    max: Option<u64>,
    spare: Option<u64>,
    now: u64,
    disk: Option<DiskSpace>,
) -> Plan {
    let mut used_by_live = BTreeSet::new();
    let mut protected = BTreeSet::new();
    let mut recent_checkout_protected = BTreeSet::new();
    let mut last_used: BTreeMap<&str, u64> = BTreeMap::new();
    let mut used_by_gone = BTreeSet::new();
    // 换下的时间：几个副本都换下了就按最晚的算
    let mut replaced_at: BTreeMap<&str, u64> = BTreeMap::new();
    for c in checkouts {
        for (e, t) in &c.used.replaced {
            let at = replaced_at.entry(e).or_default();
            *at = (*at).max(*t);
        }
    }
    for c in checkouts {
        if c.state == CheckoutState::Gone {
            used_by_gone.extend(c.used.entries.iter().map(String::as_str));
            continue;
        }
        let keep = match c.state {
            CheckoutState::InUse => true,
            CheckoutState::Unknown => now.saturating_sub(c.used.last_build) <= UNKNOWN_KEPT_FOR,
            _ => false,
        };
        let keep_low_disk = matches!(c.state, CheckoutState::InUse | CheckoutState::Unknown)
            && now.saturating_sub(c.used.last_build) <= LOW_DISK_KEEP_FOR;
        // 一轮改动的起点只在这一轮还没结束时留着
        let base = (now.saturating_sub(c.used.changed_at) <= crateshare_store::RUN_GAP)
            .then_some(&c.used.base);
        for e in c
            .used
            .entries
            .iter()
            .chain(&c.used.previous)
            .chain(base.into_iter().flatten())
        {
            used_by_live.insert(e.as_str());
            let t = last_used.entry(e).or_default();
            *t = (*t).max(c.used.last_build);
            if keep {
                protected.insert(e.as_str());
            }
            if keep_low_disk {
                recent_checkout_protected.insert(e.as_str());
            }
        }
    }
    let mut out = Plan::default();
    let mut candidates = Vec::new();
    let mut emergency_candidates = Vec::new();
    let in_use: u64 = entries
        .iter()
        .filter(|e| used_by_live.contains(e.rel.as_str()))
        .map(|e| e.bytes)
        .sum();
    out.spare = spare.unwrap_or((in_use / 8).max(SPARE_FLOOR));
    let mut unused = Vec::new();
    for e in entries {
        let rel = e.rel.as_str();
        let when = last_used.get(rel).copied().unwrap_or(0).max(e.used_at);
        let recent = now.saturating_sub(e.used_at) <= RECENT;
        // 编辑途经的版本：换下之后没人再恢复过，没人在用，就不必等
        if let Some(&at) = replaced_at.get(rel)
            && !used_by_live.contains(rel)
            && e.used_at < at
            && (e.bound || at.saturating_sub(e.built_at) <= REPLACED_SOON)
        {
            out.remove_replaced.push((e.rel.clone(), at));
            out.removed_bytes += e.bytes;
            continue;
        }
        if !recent && !used_by_live.contains(rel) {
            if used_by_gone.contains(rel) {
                out.remove_gone.push(e.rel.clone());
                out.removed_bytes += e.bytes;
                continue;
            }
            // 只有编它的副本能恢复的、那个副本又不再用：留着对谁都没用
            if e.bound || now.saturating_sub(when) > UNUSED_KEPT_FOR {
                out.remove_other.push(e.rel.clone());
                out.removed_bytes += e.bytes;
                continue;
            }
            unused.push((when, e));
        }
        out.kept_bytes += e.bytes;
        if !protected.contains(rel) && !recent {
            candidates.push((when, e));
        } else if !recent && !recent_checkout_protected.contains(rel) {
            emergency_candidates.push((when, e));
        }
    }
    // 已删副本的条目都处理掉了（别的副本在用、这次回收、或者已经不在库里）才注销它，
    // 否则下次还要按已删副本回收剩下的
    let existing: BTreeSet<&str> = entries.iter().map(|e| e.rel.as_str()).collect();
    let removing: BTreeSet<&str> = out
        .remove_gone
        .iter()
        .chain(out.remove_replaced.iter().map(|(e, _)| e))
        .map(String::as_str)
        .collect();
    out.forget = checkouts
        .iter()
        .filter(|c| c.state == CheckoutState::Gone)
        .filter(|c| {
            c.used.entries.iter().all(|e| {
                let e = e.as_str();
                !existing.contains(e) || used_by_live.contains(e) || removing.contains(e)
            })
        })
        .map(|c| c.file.clone())
        .collect();
    // 没人用的条目按容量回收：程序先走（重链只要几秒，占得最多），再按最近使用
    unused.sort_by(|a, b| {
        b.1.program
            .cmp(&a.1.program)
            .then(a.0.cmp(&b.0))
            .then(a.1.rel.cmp(&b.1.rel))
    });
    let mut unused_bytes: u64 = unused.iter().map(|(_, e)| e.bytes).sum();
    let mut gone_now = BTreeSet::new();
    for (_, e) in unused {
        if unused_bytes <= out.spare {
            break;
        }
        out.remove_other.push(e.rel.clone());
        out.removed_bytes += e.bytes;
        out.kept_bytes -= e.bytes;
        unused_bytes -= e.bytes;
        gone_now.insert(e.rel.as_str());
    }
    candidates.retain(|(_, e)| !gone_now.contains(e.rel.as_str()));
    // 和没人用的条目一个次序：同样多的字节，程序重链比库重编便宜得多
    candidates.sort_by(|a, b| {
        b.1.program
            .cmp(&a.1.program)
            .then(a.0.cmp(&b.0))
            .then(a.1.rel.cmp(&b.1.rel))
    });
    if let Some(max) = max {
        let mut kept_candidates = Vec::new();
        for (when, e) in candidates {
            if out.kept_bytes <= max {
                kept_candidates.push((when, e));
                continue;
            }
            out.remove_other.push(e.rel.clone());
            out.removed_bytes += e.bytes;
            out.kept_bytes -= e.bytes;
        }
        candidates = kept_candidates;
        if out.kept_bytes > max {
            out.over_limit = Some(out.kept_bytes);
        }
    }
    // 低磁盘紧急保护：当剩余空间低于 min(总容量 5%, 20 GiB) 时，收集全部合资格的 LRU
    // 候选（先剩余未保护条目，再 6 小时以上未构建副本的条目），不按逻辑字节数提前截断——
    // 执行期按真实 statvfs 剩余空间决定何时止损（应对 APFS 克隆与锁竞争跳过）
    if let Some(disk) = disk {
        let threshold = (disk.total / 20).min(LOW_DISK_FLOOR);
        if disk.free < threshold {
            out.low_disk = true;
            out.low_disk_threshold = Some(threshold);
            emergency_candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.rel.cmp(&b.1.rel)));
            for (_, e) in candidates.into_iter().chain(emergency_candidates) {
                out.remove_low_disk.push(e.rel.clone());
            }
        }
    }
    out
}

/// Tracks live checkout registrations during deletion so entries belonging to a
/// checkout that started building after `plan` was computed (including its
/// `previous` and in-run `base` undo entries) are never evicted.
struct LiveCheckoutsCache<'a> {
    store: &'a Store,
    max_idle: Option<u64>,
    fingerprint: Option<Vec<(String, crateshare_store::Stat)>>,
    protected: BTreeSet<String>,
    recent_protected: BTreeSet<String>,
    unreadable: bool,
}

impl<'a> LiveCheckoutsCache<'a> {
    fn new(store: &'a Store, max_idle: Option<u64>) -> Self {
        Self {
            store,
            max_idle,
            fingerprint: None,
            protected: BTreeSet::new(),
            recent_protected: BTreeSet::new(),
            unreadable: false,
        }
    }

    fn snapshot_fingerprint(&self) -> Option<Vec<(String, crateshare_store::Stat)>> {
        let dir = self.store.root().join("checkouts");
        let mut out = Vec::new();
        out.push((String::new(), crateshare_store::Stat::of(&dir).ok()?));
        for entry in fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            if let Ok(st) = crateshare_store::Stat::of(&entry.path()) {
                out.push((name, st));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Some(out)
    }

    fn refresh(&mut self, now: u64) {
        let current = self.snapshot_fingerprint();
        if self.fingerprint.is_some() && current == self.fingerprint {
            return;
        }
        self.fingerprint = current;
        self.protected.clear();
        self.recent_protected.clear();
        let Some(registered) = self.store.checkouts() else {
            // 登记突然不可读时采取最保守策略：一律视为受保护
            self.unreadable = true;
            return;
        };
        self.unreadable = false;
        for (_, used) in registered {
            let state = checkout_state(&used, self.store.root(), now, self.max_idle);
            let keep = match state {
                CheckoutState::InUse => true,
                CheckoutState::Unknown => now.saturating_sub(used.last_build) <= UNKNOWN_KEPT_FOR,
                _ => false,
            };
            let keep_low_disk = matches!(state, CheckoutState::InUse | CheckoutState::Unknown)
                && now.saturating_sub(used.last_build) <= LOW_DISK_KEEP_FOR;
            if !keep && !keep_low_disk {
                continue;
            }
            let base = (now.saturating_sub(used.changed_at) <= crateshare_store::RUN_GAP)
                .then_some(&used.base);
            for rel in used
                .entries
                .iter()
                .chain(&used.previous)
                .chain(base.into_iter().flatten())
            {
                if keep {
                    self.protected.insert(rel.clone());
                }
                if keep_low_disk {
                    self.recent_protected.insert(rel.clone());
                }
            }
        }
    }

    /// Returns `true` if `rel` is protected by any current checkout
    /// registration under either normal (`low_disk == false`) or low-disk
    /// (`low_disk == true`, 6-hour active window) rules.
    fn is_protected(&mut self, rel: &str, now: u64, low_disk: bool) -> bool {
        self.refresh(now);
        if self.unreadable {
            return true;
        }
        if low_disk {
            self.recent_protected.contains(rel)
        } else {
            self.protected.contains(rel)
        }
    }
}

/// Runs `cargo crateshare gc` on the store in `dir`, then on the build
/// directories registered in it (see [`crate::builds`]) unless
/// `after_build`, started by a build that stopped using entries;
/// `old_formats` removes the stores of older formats too; `max_idle` is
/// `crateshare.max-idle`.
#[expect(
    clippy::too_many_arguments,
    reason = "the options of `cargo crateshare gc`"
)]
pub fn gc(
    dir: &Path,
    max: Option<u64>,
    spare: Option<u64>,
    dry_run: bool,
    auto: bool,
    after_build: bool,
    old_formats: bool,
    private_profiles: &[String],
    max_idle: Option<u64>,
) -> Result<()> {
    let say = |msg: String| {
        if !auto {
            println!("{msg}");
        }
    };
    if auto {
        lower_priority();
    }
    // 只看已有的库，不新建任何东西
    let opened = Store::open_existing(dir).map_err(|e| {
        format!(
            "cannot read the store in `{}`, nothing was removed: {e}",
            dir.display()
        )
    })?;
    let Some(store) = opened else {
        list_or_remove_old_formats(dir, dry_run, old_formats, after_build, false, &say)?;
        say(format!("{} is empty", dir.display()));
        return Ok(());
    };
    // 预览不加锁、不写任何文件
    if dry_run {
        return clean(
            dir,
            &store,
            max,
            spare,
            true,
            after_build,
            old_formats,
            private_profiles,
            max_idle,
            &say,
        );
    }
    let root = store.root();
    let take = |name: &str| fs::remove_file(root.join(name)).is_ok();
    let mut full = !after_build;
    let mut rounds = 0;
    // 先留下请求再抢锁：正在跑的那个放锁后再看一眼时就能看到；抢到了就自己做
    let _ = fs::write(root.join(if full { GC_FULL } else { GC_AGAIN }), b"");
    loop {
        // 同一时间只跑一个：清理可能由几个构建同时触发。锁放在库目录这一级，只有旧格式库
        // 时也锁得住
        let Some(lock) = lock_gc(dir)? else {
            say("another `cargo crateshare gc` is running; it cleans again once done".to_owned());
            return Ok(());
        };
        loop {
            full |= take(GC_FULL);
            take(GC_AGAIN);
            clean(
                dir,
                &store,
                max,
                spare,
                false,
                !full,
                old_formats,
                private_profiles,
                max_idle,
                &say,
            )?;
            rounds += 1;
            full = false;
            let asked = root.join(GC_AGAIN).exists() || root.join(GC_FULL).exists();
            // 构建一直在换下条目时不一直清：请求留着，下一个构建会再起一个
            if !asked || rounds >= MAX_ROUNDS {
                break;
            }
        }
        drop(lock);
        // 放锁前后来的请求，发请求的那个可能因拿不到锁已经走了：再看一眼
        let asked = root.join(GC_AGAIN).exists() || root.join(GC_FULL).exists();
        if !asked || rounds >= MAX_ROUNDS {
            return Ok(());
        }
    }
}

/// One cleaning of the store in `dir`, see [`gc`]; `after_build` leaves the
/// build directories to the hourly cleaning.
#[expect(
    clippy::too_many_arguments,
    reason = "the options of `cargo crateshare gc`"
)]
fn clean(
    dir: &Path,
    store: &Store,
    max: Option<u64>,
    spare: Option<u64>,
    dry_run: bool,
    after_build: bool,
    old_formats: bool,
    private_profiles: &[String],
    max_idle: Option<u64>,
    say: &dyn Fn(String),
) -> Result<()> {
    let now = now();
    let Some(registered) = store.checkouts() else {
        // 有登记读不出来：不知道哪些条目在用，这次什么都不删
        eprintln_warning(&format!(
            "cannot read the registrations in `{}`; nothing was removed",
            store.root().join("checkouts").display()
        ));
        return Ok(());
    };
    // 登记读得出来才动旧格式库
    list_or_remove_old_formats(dir, dry_run, old_formats, after_build, true, say)?;
    let (entries, bare) = list_entries(store, now);
    let checkouts = registered
        .into_iter()
        .map(|(file, used)| {
            let state = checkout_state(&used, store.root(), now, max_idle);
            CheckoutInfo { file, used, state }
        })
        .collect::<Vec<_>>();
    let plan = plan_with_disk(&entries, &checkouts, max, spare, now, disk_space(dir));

    let count = |s| checkouts.iter().filter(|c| c.state == s).count();
    say(format!(
        "{}: {} entries ({}); {} build directories registered: {} in use, {} idle, {} gone, \
         {} that cannot be told",
        dir.display(),
        entries.len(),
        size(plan.kept_bytes + plan.removed_bytes),
        checkouts.len(),
        count(CheckoutState::InUse),
        count(CheckoutState::Idle),
        count(CheckoutState::Gone),
        count(CheckoutState::Unknown),
    ));
    if dry_run {
        say(format!(
            "would remove {} entries ({}){}",
            plan.remove_gone.len() + plan.remove_other.len() + plan.remove_replaced.len(),
            size(plan.removed_bytes),
            if plan.low_disk && !plan.remove_low_disk.is_empty() {
                format!(
                    ", plus up to {} under low disk space",
                    plan.remove_low_disk.len()
                )
            } else {
                String::new()
            }
        ));
        if !bare.is_empty() {
            say(format!(
                "would remove {} directories of units without entries",
                bare.len()
            ));
        }
        if !after_build {
            clean_builds(
                store,
                &checkouts,
                private_profiles,
                max_idle,
                now,
                true,
                say,
            );
        }
        return Ok(());
    }

    let (mut removed, mut removed_bytes, mut skipped) = (0, 0, 0);
    let mut all_gone_removed = true;
    let recently = now.saturating_sub(RECENT);
    let mut live = LiveCheckoutsCache::new(store, max_idle);
    let gone = plan.remove_gone.iter().map(|r| (r, true, recently));
    let other = plan.remove_other.iter().map(|r| (r, false, recently));
    // 提前删的条目也可能是已删副本用过的：没删成就先不注销；
    // 所有删除路径均在双锁临界区内统一复核最新活跃登记，防长构建在计划后完成登记被误删
    let replaced = plan.remove_replaced.iter().map(|(r, at)| (r, true, *at));
    for (rel, of_gone, kept_if_used_after) in gone.chain(other).chain(replaced) {
        match remove_entry(store, rel, kept_if_used_after, &mut live, false) {
            Ok(Some(bytes)) => {
                removed += 1;
                removed_bytes += bytes;
            }
            Ok(None) => {
                skipped += 1;
                all_gone_removed &= !of_gone;
            }
            Err(e) => {
                say(format!("cannot remove `{rel}`: {e}"));
                all_gone_removed &= !of_gone;
            }
        }
    }
    // 低磁盘紧急驱逐：按真实 statvfs 剩余空间逐条推进，释放够阈值立即停止，
    // 且在 checkouts.lock + unit.lock 互斥临界区内复核最新登记并原子改名
    let mut low_disk_evicted = false;
    if let Some(threshold) = plan.low_disk_threshold {
        for rel in &plan.remove_low_disk {
            let Some(current_disk) = disk_space(dir) else {
                break;
            };
            if current_disk.free >= threshold {
                break;
            }
            let cur_now = self::now();
            match remove_entry(store, rel, cur_now.saturating_sub(RECENT), &mut live, true) {
                Ok(Some(bytes)) => {
                    removed += 1;
                    removed_bytes += bytes;
                    low_disk_evicted = true;
                }
                Ok(None) => {
                    skipped += 1;
                }
                Err(e) => {
                    say(format!("cannot remove `{rel}`: {e}"));
                }
            }
        }
    }
    // 已删副本的条目都删掉了才注销它们，没删成的下次还按已删副本回收；
    // 注销前再看一眼：同一个构建目录可能已经重新建起来、重新登记了
    if all_gone_removed {
        for file in &plan.forget {
            let again = CheckoutUse::read_with_mtime(file);
            if again.is_some_and(|u| {
                checkout_state(&u, store.root(), now, max_idle) == CheckoutState::Gone
            }) {
                let _ = fs::remove_file(file);
            }
        }
    }
    clean_tmp(store, now);
    store.clean_stale_built_deps();
    if !after_build {
        let _ = fs::write(store.root().join("gc-stamp"), b"");
    }
    // 构建按这个数决定要不要提前清理：存进来的超过它的一半就提前跑
    let _ = fs::write(store.root().join("gc-spare"), plan.spare.to_string());
    say(format!(
        "removed {removed} entries ({}){}{}",
        size(removed_bytes),
        if skipped > 0 {
            format!(", skipped {skipped} in use by builds")
        } else {
            String::new()
        },
        if plan.low_disk && low_disk_evicted {
            " (low disk space)"
        } else {
            ""
        }
    ));
    let bare = bare
        .iter()
        .filter(|unit| store.remove_bare_unit(unit).unwrap_or(false))
        .count();
    if bare > 0 {
        say(format!(
            "removed {bare} directories of units without entries"
        ));
    }
    if let Some(bytes) = plan.over_limit {
        // 保留的条目本身就超了上限：不删，只提醒
        eprintln_warning(&format!(
            "the entries kept take {}, more than the limit; nothing of theirs was removed",
            size(bytes)
        ));
    }
    if !after_build {
        clean_builds(
            store,
            &checkouts,
            private_profiles,
            max_idle,
            now,
            false,
            say,
        );
    }
    Ok(())
}

/// Cleans the build directories still there, emptying those that have not
/// built for longer than `max_idle`, then the incremental caches kept in the
/// store, see [`crate::builds`].
fn clean_builds(
    store: &Store,
    checkouts: &[CheckoutInfo],
    private_profiles: &[String],
    max_idle: Option<u64>,
    now: u64,
    dry_run: bool,
    say: &dyn Fn(String),
) {
    for c in checkouts {
        if !matches!(c.state, CheckoutState::InUse | CheckoutState::Idle) {
            continue;
        }
        let build = Path::new(&c.used.build_dir);
        // 构建一开始就刷新登记的修改时间：合进来才算得准多久没构建
        let last_build =
            CheckoutUse::read_with_mtime(&c.file).map_or(c.used.last_build, |u| u.last_build);
        if let Some(limit) = max_idle
            && now.saturating_sub(last_build) > limit
        {
            let done = crate::builds::clear_idle(build, now, dry_run, limit, Some(&c.file));
            if done.profiles + done.busy > 0 {
                say(format!(
                    "{}: has not built for {}; {} what Cargo built in {} profile directories \
                     ({}, part of it shared with the store){}",
                    build.display(),
                    ago(now.saturating_sub(last_build)),
                    if dry_run { "would remove" } else { "removed" },
                    done.profiles,
                    size(done.bytes),
                    if done.busy > 0 {
                        format!("; {} profiles skipped while building", done.busy)
                    } else {
                        String::new()
                    }
                ));
            }
            continue;
        }
        // 以前的版本登记的是旧布局的位置：不往那里放，那个版本的 gc 会认错
        let starts = c
            .used
            .incremental_starts
            .as_ref()
            .filter(|r| {
                r.strip_prefix(crateshare_store::incremental::STARTS)
                    .is_some_and(|k| k.starts_with('/'))
            })
            .map(|r| store.root().join(r));
        let idle_inc = (now.saturating_sub(c.used.last_build) > DAY).then_some(DAY);
        let done = crate::builds::clean_checkout(
            build,
            private_profiles,
            now,
            dry_run,
            starts.as_deref(),
            idle_inc,
            Some(&c.file),
        );
        if done.units + done.incremental + done.old_layout + done.objects == 0 && done.busy == 0 {
            continue;
        }
        say(format!(
            "{}: {} {} unit directories, {} incremental caches, {} directories of the old \
             layout and {} object files left beside libraries ({}, part of it shared with the \
             store){}",
            build.display(),
            if dry_run { "would remove" } else { "removed" },
            done.units,
            done.incremental,
            done.old_layout,
            done.objects,
            size(done.bytes),
            if done.busy > 0 {
                format!("; {} profiles skipped while building", done.busy)
            } else {
                String::new()
            }
        ));
    }
    let removed = crate::builds::clean_starts(store.root(), now, dry_run)
        + crate::builds::clean_shared_incremental(store.root(), now, dry_run);
    if removed > 0 {
        say(format!(
            "{} {removed} incremental caches kept in the store",
            if dry_run { "would remove" } else { "removed" }
        ));
    }
}

#[allow(clippy::print_stderr, reason = "a command line tool reporting")]
fn eprintln_warning(msg: &str) {
    eprintln!("warning: {msg}");
}

pub(crate) fn now() -> u64 {
    secs(SystemTime::now())
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// When `path` was last modified, in seconds since the Unix epoch.
pub(crate) fn modified(path: &Path) -> Option<u64> {
    fs::metadata(path).and_then(|m| m.modified()).ok().map(secs)
}

/// Every entry of the store, with its size and when it was last used, and
/// the directories of units that hold none and were not changed for an hour.
fn list_entries(store: &Store, now: u64) -> (Vec<EntryInfo>, Vec<PathBuf>) {
    let (mut out, mut bare) = (Vec::new(), Vec::new());
    let Ok(prefixes) = fs::read_dir(store.root().join("units")) else {
        return (out, bare);
    };
    for prefix in prefixes.flatten() {
        let Ok(units) = fs::read_dir(prefix.path()) else {
            continue;
        };
        for unit in units.flatten() {
            let mut list = match fs::read_dir(unit.path().join("entries")) {
                Ok(list) => list.flatten().peekable(),
                Err(e) => {
                    // 条目删掉后剩下的锁和输入清单：不清的话越积越多，每次清理都要走一遍
                    if e.kind() == io::ErrorKind::NotFound && idle(&unit.path(), now) {
                        bare.push(unit.path());
                    }
                    continue;
                }
            };
            if list.peek().is_none() && idle(&unit.path(), now) {
                bare.push(unit.path());
                continue;
            }
            for entry in list {
                let dir = entry.path();
                let Some(rel) = store.relative(&dir) else {
                    continue;
                };
                // 恢复时会刷新条目目录的修改时间；清单读不出来的条目只看目录时间
                let loaded = Entry::load(&dir);
                let built_at = loaded
                    .as_ref()
                    .map_or(0, |e| e.manifest.provenance.built_at);
                let program = loaded.as_ref().is_some_and(|e| {
                    e.manifest
                        .files
                        .iter()
                        .any(|(name, _)| !name.contains('.') || name.ends_with(".exe"))
                });
                out.push(EntryInfo {
                    rel,
                    bytes: loaded
                        .as_ref()
                        .and_then(Entry::recorded_bytes)
                        .unwrap_or_else(|| tree_bytes(&dir)),
                    used_at: modified(&dir).unwrap_or(0).max(built_at),
                    built_at,
                    program,
                    bound: loaded.as_ref().is_some_and(|e| e.manifest.bound.is_some()),
                });
            }
        }
    }
    (out, bare)
}

/// Whether the directory of a unit was not changed for an hour.
fn idle(unit: &Path, now: u64) -> bool {
    modified(unit).is_some_and(|t| now.saturating_sub(t) > HOUR)
}

pub(crate) fn tree_bytes(dir: &Path) -> u64 {
    let mut bytes = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(list) = fs::read_dir(&d) else {
            continue;
        };
        for e in list.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => bytes += m.len(),
                Err(_) => {}
            }
        }
    }
    bytes
}

/// How long a build directory that does not build stays in use: a week, or
/// `crateshare.max-idle` when that is shorter. `gc` empties it then, and what
/// only it used would otherwise stay in the store above the size limit.
fn in_use_for(max_idle: Option<u64>) -> u64 {
    max_idle.map_or(IN_USE_FOR, |idle| idle.min(IN_USE_FOR))
}

/// Whether a registered build directory is in use, idle, gone, or cannot
/// be told. Gone only when it is reported missing, and the nearest directory
/// above it that exists is on the volume it was registered on, see
/// [`on_registered_volume`]: a volume not mounted, or an error reading, is not
/// taken for a removal.
pub(crate) fn checkout_state(
    used: &CheckoutUse,
    store_root: &Path,
    now: u64,
    max_idle: Option<u64>,
) -> CheckoutState {
    let build = Path::new(&used.build_dir);
    match fs::metadata(build) {
        // 同一路径上出现的是另一块卷上的目录（原来的盘掉了）：看不出来
        Ok(m) if m.is_dir() && !same_registered_volume(&m, used, store_root) => {
            return CheckoutState::Unknown;
        }
        Ok(m) if m.is_dir() => {
            return if now.saturating_sub(used.last_build) <= in_use_for(max_idle) {
                CheckoutState::InUse
            } else {
                CheckoutState::Idle
            };
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return CheckoutState::Unknown,
    }
    for above in build.ancestors().skip(1) {
        match fs::metadata(above) {
            Ok(m) if m.is_dir() => {
                return if on_registered_volume(&m, above, used, store_root) {
                    CheckoutState::Gone
                } else {
                    CheckoutState::Unknown
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return CheckoutState::Unknown,
        }
    }
    CheckoutState::Unknown
}

/// Whether an existing build directory is on the volume it was registered
/// on, where volumes are numbered.
#[cfg(unix)]
fn same_registered_volume(found: &fs::Metadata, used: &CheckoutUse, store_root: &Path) -> bool {
    let build = Path::new(&used.build_dir);
    used.volume.is_none() || on_registered_volume(found, build, used, store_root)
}

#[cfg(not(unix))]
fn same_registered_volume(_found: &fs::Metadata, _used: &CheckoutUse, _store_root: &Path) -> bool {
    true
}

/// Whether `found` has the volume number registered, or is on the store's
/// volume: builds only share with a store on their own volume, and an external
/// disk gets another number each time it is mounted.
#[cfg(unix)]
fn on_registered_volume(
    found: &fs::Metadata,
    _above: &Path,
    used: &CheckoutUse,
    store_root: &Path,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    used.volume == Some(found.dev())
        || fs::metadata(store_root).is_ok_and(|m| m.dev() == found.dev())
}

/// Without volume numbers: gone only when the checkout itself is still there
/// and only its build directory inside it was removed.
#[cfg(not(unix))]
fn on_registered_volume(
    _found: &fs::Metadata,
    above: &Path,
    used: &CheckoutUse,
    _store_root: &Path,
) -> bool {
    let checkout = Path::new(&used.checkout);
    Path::new(&used.build_dir).starts_with(checkout) && above.starts_with(checkout)
}

/// Removes an entry, unless a build holds its unit, holds `checkouts.lock`
/// (`touch`/`register`), restored it after `kept_if_used_after`, or revived a
/// checkout protecting it: returns `Ok(None)` then. `Ok(Some(bytes))` with the
/// bytes removed.
fn remove_entry(
    store: &Store,
    rel: &str,
    kept_if_used_after: u64,
    live: &mut LiveCheckoutsCache<'_>,
    low_disk: bool,
) -> io::Result<Option<u64>> {
    let dir = store.root().join(rel);
    let Some(unit) = dir.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(unit.join("lock"))?;
    // 锁不上（被占用或文件系统不支持）就不删
    if lock.try_lock().is_err() {
        return Ok(None);
    }
    // 与 Store::touch / Store::register 共用 checkouts.lock 非阻塞独占锁：
    // 若有构建正在刷新登记或条目 mtime，直接跳过；拿锁后在同一临界区内完成
    // 活跃登记复核、mtime 复查与原子改名，把耗时的 tree_bytes/删除放到锁外
    let checkouts_lock = match store.try_lock_checkouts_exclusive() {
        Ok(Some(guard)) => guard,
        Ok(None) | Err(_) => return Ok(None),
    };
    if live.is_protected(rel, now(), low_disk) {
        return Ok(None);
    }
    // 计划之后又被恢复或 touch 过：正在用，留着。时间只到秒：同一秒的算作之后
    if modified(&dir).is_some_and(|t| t >= kept_if_used_after) {
        return Ok(None);
    }
    // 先挪进 tmp/ 再放锁统计大小并删除：别的构建要么看到完整的条目，要么看不到
    let doomed = store.root().join("tmp").join(format!(
        "gc-{}-{}",
        std::process::id(),
        rel.replace('/', "-")
    ));
    fs::rename(&dir, &doomed)?;
    let entries = unit.join("entries");
    if fs::read_dir(&entries).is_ok_and(|mut d| d.next().is_none()) {
        let _ = fs::remove_dir(&entries);
    }
    drop(checkouts_lock);
    drop(lock);
    let bytes = tree_bytes(&doomed);
    remove_tree(&doomed)?;
    Ok(Some(bytes))
}

/// Takes the lock of `gc` in the store directory: `None` when another
/// `gc` holds it.
fn lock_gc(dir: &Path) -> Result<Option<fs::File>> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("gc.lock"))
        .map_err(|e| e.to_string())?;
    Ok(lock.try_lock().is_ok().then_some(lock))
}

/// Lists the stores of older formats in `dir`, or removes, unless
/// previewing, those nothing wrote to for [`OLD_FORMAT_KEPT_FOR`] (not in a
/// cleaning started by a build, `after_build`) or all of them when asked
/// (`remove`), holding the lock of `gc` (taken here unless `locked`).
fn list_or_remove_old_formats(
    dir: &Path,
    dry_run: bool,
    remove: bool,
    after_build: bool,
    locked: bool,
    say: &dyn Fn(String),
) -> Result<()> {
    let now = now();
    let old: Vec<(PathBuf, Option<u64>)> = older_formats(dir)
        .into_iter()
        .map(|p| {
            let at = last_written(&p);
            (p, at)
        })
        .collect();
    let idle = |at: &Option<u64>| at.is_some_and(|t| now.saturating_sub(t) > OLD_FORMAT_KEPT_FOR);
    let doomed: Vec<&PathBuf> = old
        .iter()
        .filter(|(_, at)| remove || (!after_build && idle(at)))
        .map(|(p, _)| p)
        .collect();
    let leftovers = gone_old_formats(dir);
    if dry_run || (doomed.is_empty() && leftovers.is_empty()) {
        for (path, at) in &old {
            let when = match at {
                _ if remove => "would be removed".to_owned(),
                Some(_) if idle(at) => "would be removed: nothing wrote to it for a day".to_owned(),
                Some(t) => format!(
                    "removed once nothing wrote to it for a day (last written {} ago), or at \
                     once with `cargo crateshare gc --old-formats`",
                    ago(now.saturating_sub(*t))
                ),
                None => "kept while it cannot be read".to_owned(),
            };
            say(format!(
                "`{}` is a store of an older format, never read again; {when}",
                path.display()
            ));
        }
        return Ok(());
    }
    // 同一进程里再锁同一个文件也会失败：调用方拿着锁时不再拿
    let _lock = if locked {
        None
    } else {
        match lock_gc(dir)? {
            Some(lock) => Some(lock),
            None => {
                say("another `cargo crateshare gc` is running".to_owned());
                return Ok(());
            }
        }
    };
    // 先改名再删：删到一半停下时剩下的仍认得出来，下次接着删；改名不成就原地删
    for path in doomed {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let gone = dir.join(format!(
            "{OLD_FORMAT_GONE}{}-{}",
            name.trim_start_matches('v'),
            std::process::id()
        ));
        let target = if fs::rename(path, &gone).is_ok() {
            gone
        } else {
            path.clone()
        };
        match remove_tree(&target) {
            Ok(()) => say(format!(
                "removed the store of an older format, `{}`",
                path.display()
            )),
            Err(e) => say(format!("cannot remove `{}`: {e}", path.display())),
        }
    }
    for path in leftovers {
        let _ = remove_tree(&path);
    }
    Ok(())
}

/// What earlier removals of stores of older formats left in `dir`.
fn gone_old_formats(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(OLD_FORMAT_GONE))
                && fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir())
        })
        .map(|e| e.path())
        .collect()
}

/// When anything last wrote to the store of an older format `old`, as far
/// as the builds of its version show: the store, what it holds at its top,
/// the registrations every build writes, its staging directory and the
/// directories of its units' prefixes. `None` when one cannot be read.
fn last_written(old: &Path) -> Option<u64> {
    let mut newest = modified(old)?;
    for sub in ["", "checkouts", "tmp", "units"] {
        let dir = old.join(sub);
        let list = match fs::read_dir(&dir) {
            Ok(list) => list,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !sub.is_empty() => continue,
            Err(_) => return None,
        };
        for e in list {
            let m = e.ok()?.metadata().ok()?;
            newest = newest.max(m.modified().ok().map(secs)?);
        }
    }
    Some(newest)
}

/// `secs` seconds, roughly, in the largest unit that fits.
fn ago(secs: u64) -> String {
    match secs {
        s if s >= DAY => format!("{} days", s / DAY),
        s if s >= HOUR => format!("{} hours", s / HOUR),
        s => format!("{} minutes", s / 60),
    }
}

/// The stores of older formats in `dir`: directories `v<N>` holding only
/// what a store holds.
fn older_formats(dir: &Path) -> Vec<PathBuf> {
    const STORE_NAMES: [&str; 18] = [
        "units",
        "tmp",
        "id",
        "checkouts",
        "checkouts.lock",
        "built-deps",
        "gc-stamp",
        "gc-after-stamp",
        "gc.lock",
        "gc-spare",
        "gc-added",
        GC_AGAIN,
        GC_FULL,
        "probes",
        "incremental",
        crateshare_store::incremental::STARTS,
        crateshare_store::incremental::SHARED,
        crateshare_store::incremental::SHARED_LOCKS,
    ];
    let Ok(list) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in list.flatten() {
        let path = e.path();
        let older = e
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix('v'))
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v < crateshare_store::FORMAT);
        if !older || !path.join("units").is_dir() {
            continue;
        }
        // 改了名没删完的残余也是库自己的；访达打开过的目录里会多一个 .DS_Store
        let only_store = fs::read_dir(&path).is_ok_and(|l| {
            l.flatten().all(|e| {
                e.file_name().to_str().is_some_and(|n| {
                    STORE_NAMES.contains(&n)
                        || n.starts_with(".crateshare-gone-")
                        || n == ".DS_Store"
                })
            })
        });
        if only_store {
            out.push(path);
        }
    }
    out
}

/// Removes what interrupted builds left in `tmp/` more than a day ago.
fn clean_tmp(store: &Store, now: u64) {
    let Ok(list) = fs::read_dir(store.root().join("tmp")) else {
        return;
    };
    for e in list.flatten() {
        if modified(&e.path()).is_some_and(|t| now.saturating_sub(t) > DAY) {
            let _ = remove_tree(&e.path());
        }
    }
}

#[cfg(unix)]
pub(crate) fn lower_priority() {
    // SAFETY: a libc call on the current process.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

/// Lowers the priority of this process, and of those it starts from now on.
#[cfg(windows)]
pub(crate) fn lower_priority() {
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
    };
    // SAFETY: a Win32 call on the current process.
    unsafe {
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn lower_priority() {}

/// Returns available and total space of the volume holding `path`.
#[cfg(unix)]
fn disk_space(path: &Path) -> Option<DiskSpace> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated and `stat` is valid writable memory.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let unit = if stat.f_frsize > 0 {
        u128::from(stat.f_frsize)
    } else {
        u128::from(stat.f_bsize)
    };
    let free = (u128::from(stat.f_bavail) * unit).min(u128::from(u64::MAX)) as u64;
    let total = (u128::from(stat.f_blocks) * unit).min(u128::from(u64::MAX)) as u64;
    (total > 0).then_some(DiskSpace { free, total })
}

/// Returns available and total space of the volume holding `path`.
#[cfg(windows)]
fn disk_space(path: &Path) -> Option<DiskSpace> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut free, mut total) = (0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated, the out pointers point to locals.
    let ok =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) };
    (ok != 0 && total > 0).then_some(DiskSpace { free, total })
}

#[cfg(not(any(unix, windows)))]
fn disk_space(_path: &Path) -> Option<DiskSpace> {
    None
}

/// Parses `crateshare.max-size` / `--max`: accepts `"none"` / `"unlimited"`,
/// `"auto"` / `"default"`, or a byte size like `"50GB"`.
pub fn parse_max_size(s: &str) -> Option<MaxSize> {
    match s.trim().to_ascii_lowercase().as_str() {
        "none" | "unlimited" => Some(MaxSize::Unlimited),
        "auto" | "default" => Some(MaxSize::Default),
        _ => parse_size(s).map(MaxSize::Bytes),
    }
}

/// Parses a size like `40GB`, `512MB` or `1.5TB` (powers of 1024).
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return None,
    };
    Some((num * mult as f64) as u64)
}

/// Parses `crateshare.max-idle`: a time like `24h`, `30d`, `1w`, `90m` or
/// `3600` (seconds); `Some(None)` for `"none"` / `"never"`, which turn it off.
pub fn parse_duration(s: &str) -> Option<Option<u64>> {
    let s = s.trim();
    if matches!(s.to_ascii_lowercase().as_str(), "none" | "never" | "off") {
        return Some(None);
    }
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hour" | "hours" => HOUR,
        "d" | "day" | "days" => DAY,
        "w" | "week" | "weeks" => 7 * DAY,
        _ => return None,
    };
    (num >= 0.0).then(|| Some((num * mult as f64) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000 * DAY;

    fn entry(rel: &str, bytes: u64, used_at: u64) -> EntryInfo {
        EntryInfo {
            rel: rel.into(),
            bytes,
            used_at,
            built_at: used_at,
            program: rel.starts_with("bin"),
            bound: rel.starts_with("bound"),
        }
    }

    fn checkout(state: CheckoutState, last_build: u64, entries: &[&str]) -> CheckoutInfo {
        CheckoutInfo {
            file: PathBuf::from(format!("{state:?}-{last_build}.json")),
            used: CheckoutUse {
                last_build,
                entries: entries.iter().map(|e| e.to_string()).collect(),
                ..CheckoutUse::default()
            },
            state,
        }
    }

    #[test]
    fn older_formats_are_told_by_what_a_store_holds() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("v2");
        for d in ["units", "probes", "incremental", "checkouts"] {
            fs::create_dir_all(old.join(d)).unwrap();
        }
        for f in [GC_AGAIN, GC_FULL, "gc-stamp"] {
            fs::write(old.join(f), b"").unwrap();
        }
        assert_eq!(older_formats(dir.path()), [old.clone()]);
        // 改了名没删完的残余不妨碍认出旧库
        fs::create_dir_all(old.join(".crateshare-gone-1-1")).unwrap();
        assert_eq!(older_formats(dir.path()), [old.clone()]);
        // 访达写的 .DS_Store 也不妨碍
        fs::write(old.join(".DS_Store"), b"").unwrap();
        assert_eq!(older_formats(dir.path()), [old.clone()]);
        // 认不出来的东西：不当旧库
        fs::write(old.join("notes.txt"), b"").unwrap();
        assert!(older_formats(dir.path()).is_empty());
    }

    #[test]
    fn older_formats_go_once_nothing_wrote_to_them_for_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("v2");
        for d in ["units/ab", "checkouts", "tmp"] {
            fs::create_dir_all(old.join(d)).unwrap();
        }
        fs::write(old.join("checkouts/c.json"), b"{}").unwrap();
        let quiet = |_: String| {};
        let age_all = |secs: u64| {
            let t = filetime::FileTime::from_unix_time((now() - secs) as i64, 0);
            for p in [
                "units/ab",
                "units",
                "checkouts/c.json",
                "checkouts",
                "tmp",
                "",
            ] {
                filetime::set_file_mtime(old.join(p), t).unwrap();
            }
        };
        // 两小时前还有构建写过：留着，构建触发的清理和预览也不删
        age_all(2 * HOUR);
        list_or_remove_old_formats(dir.path(), false, false, false, false, &quiet).unwrap();
        assert!(old.exists());
        // 一天多没写过：预览、构建触发的清理不删，每小时那次删
        age_all(DAY + HOUR);
        list_or_remove_old_formats(dir.path(), true, false, false, false, &quiet).unwrap();
        list_or_remove_old_formats(dir.path(), false, false, true, false, &quiet).unwrap();
        assert!(old.exists());
        // 登记刚被旧版本写过：还在用
        fs::write(old.join("checkouts/c.json"), b"{}").unwrap();
        list_or_remove_old_formats(dir.path(), false, false, false, false, &quiet).unwrap();
        assert!(old.exists());
        age_all(DAY + HOUR);
        list_or_remove_old_formats(dir.path(), false, false, false, false, &quiet).unwrap();
        assert!(!old.exists());
        // 删到一半停下的残余：下次删掉
        let left = dir.path().join(format!("{OLD_FORMAT_GONE}3-1"));
        fs::create_dir_all(left.join("units")).unwrap();
        let recent = dir.path().join("v3");
        fs::create_dir_all(recent.join("units")).unwrap();
        // --old-formats：刚写过的也删
        list_or_remove_old_formats(dir.path(), false, true, false, false, &quiet).unwrap();
        assert!(!left.exists() && !recent.exists());
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["gc.lock"]);
    }

    #[test]
    fn units_left_without_entries_are_listed_once_idle() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let units = store.root().join("units").join("ab");
        // 删掉条目后剩下的两种样子：没有 entries，或它是空的
        for unit in ["ab01", "ab02"] {
            fs::create_dir_all(units.join(unit)).unwrap();
            fs::write(units.join(unit).join("lock"), b"").unwrap();
            fs::write(units.join(unit).join("inputs.json"), b"[]").unwrap();
        }
        fs::create_dir(units.join("ab02").join("entries")).unwrap();
        let entry = units.join("ab03").join("entries").join("e");
        fs::create_dir_all(entry.join("files")).unwrap();
        fs::write(entry.join("files").join("libx.rlib"), b"rlib").unwrap();
        let (entries, bare) = list_entries(&store, now());
        assert_eq!((entries.len(), bare.len()), (1, 0));
        // 没有记下大小的条目照样逐个文件量
        assert_eq!(entries[0].bytes, 4);
        let (entries, mut bare) = list_entries(&store, now() + 2 * HOUR);
        bare.sort();
        assert_eq!(entries.len(), 1);
        assert_eq!(bare, [units.join("ab01"), units.join("ab02")]);
        assert!(bare.iter().all(|u| store.remove_bare_unit(u).unwrap()));
        assert!(entry.exists());
    }

    #[test]
    fn requests_made_while_another_gc_runs_are_left_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = Store::open(dir.path()).unwrap().root().to_path_buf();
        let held = lock_gc(dir.path()).unwrap().unwrap();
        gc(dir.path(), None, None, false, false, true, false, &[], None).unwrap();
        assert!(root.join(GC_AGAIN).exists() && !root.join(GC_FULL).exists());
        gc(
            dir.path(),
            None,
            None,
            false,
            false,
            false,
            false,
            &[],
            None,
        )
        .unwrap();
        assert!(root.join(GC_FULL).exists());
        drop(held);
        // 拿到锁的这次把留下的请求都做掉。别的测试线程起子进程时，子进程 exec 之前会短暂
        // 继承这把锁：拿不到就稍后再试
        for _ in 0..100 {
            gc(dir.path(), None, None, false, false, true, false, &[], None).unwrap();
            if !root.join(GC_AGAIN).exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!root.join(GC_AGAIN).exists() && !root.join(GC_FULL).exists());
        assert!(root.join("gc-stamp").exists());
    }

    #[test]
    fn versions_edits_went_through_go_at_once() {
        let entries = [
            entry("v1", 10, NOW - 60),
            entry("v2", 10, NOW - 30),
            entry("v3", 10, NOW - 10),
            // 用了两天的分支版本：照常留作切回去用
            entry("branch", 10, NOW - 2 * DAY),
            // 换下之后又被恢复过
            entry("again", 10, NOW - 5),
            // 别的副本在用
            entry("shared", 10, NOW - 60),
            // 只有编它的副本能恢复
            entry("bound-old", 10, NOW - 2 * DAY),
        ];
        let mut a = checkout(CheckoutState::InUse, NOW, &["v3"]);
        a.used.previous = ["v2".to_owned()].into();
        a.used.replaced = ["v1", "branch", "again", "shared", "bound-old"]
            .map(|e| (e.to_owned(), NOW - 30))
            .into();
        let b = checkout(CheckoutState::InUse, NOW, &["shared"]);
        let p = plan(&entries, &[a, b], None, None, NOW);
        // 一轮改动结束一小时后，起点不再留着：只有编它的副本能恢复的就删
        let base_entries = [
            entry("bound-base", 10, NOW - DAY),
            entry("base", 10, NOW - DAY),
        ];
        let mut c = checkout(CheckoutState::InUse, NOW, &[]);
        c.used.base = ["bound-base".to_owned(), "base".to_owned()].into();
        c.used.changed_at = NOW - 30;
        let during = plan(&base_entries, std::slice::from_ref(&c), None, None, NOW);
        assert!(during.remove_other.is_empty());
        c.used.changed_at = NOW - 2 * HOUR;
        let after = plan(&base_entries, &[c], None, None, NOW);
        assert_eq!(after.remove_other, ["bound-base"]);
        assert_eq!(
            p.remove_replaced,
            [
                ("v1".to_owned(), NOW - 30),
                ("bound-old".to_owned(), NOW - 30)
            ]
        );
        assert!(p.remove_other.is_empty());
        assert_eq!(p.removed_bytes, 20);
    }

    #[test]
    fn gone_checkouts_free_what_only_they_used() {
        let old = NOW - DAY;
        let entries = [
            entry("a", 10, old),
            entry("b", 10, old),
            entry("c", 10, old),
            entry("fresh", 10, NOW - 60),
        ];
        let checkouts = [
            checkout(CheckoutState::Gone, old, &["a", "b", "fresh"]),
            checkout(CheckoutState::InUse, NOW, &["b"]),
        ];
        let p = plan(&entries, &checkouts, None, None, NOW);
        // 刚用过的条目（可能正在被恢复）不删，已删副本的登记也留着，下次再回收
        assert_eq!(p.remove_gone, ["a"]);
        assert!(p.remove_other.is_empty());
        assert!(p.forget.is_empty());
        assert_eq!((p.removed_bytes, p.kept_bytes), (10, 30));
        let later = plan(&entries[..3], &checkouts, None, None, NOW);
        assert_eq!(later.forget.len(), 1);
    }

    #[test]
    fn the_limit_removes_the_least_recently_used_not_kept() {
        let entries = [
            entry("unknown", 10, NOW - 10 * DAY),
            entry("idle", 10, NOW - 10 * DAY),
            entry("used", 10, NOW - 10 * DAY),
            entry("new", 10, NOW - 2 * DAY),
        ];
        let checkouts = [
            checkout(CheckoutState::Idle, NOW - 9 * DAY, &["idle"]),
            checkout(CheckoutState::InUse, NOW, &["used"]),
            checkout(CheckoutState::Unknown, NOW - 10 * DAY, &["unknown"]),
        ];
        // 状态看不出的副本一个月内保留；先删 idle（9 天前），再删 new（2 天前）
        let p = plan(&entries, &checkouts, Some(20), None, NOW);
        assert_eq!(p.remove_other, ["idle", "new"]);
        assert_eq!(p.over_limit, None);
        let p = plan(&entries, &checkouts, Some(10), None, NOW);
        assert_eq!(p.remove_other, ["idle", "new"]);
        assert_eq!(p.over_limit, Some(20));
    }

    #[test]
    fn the_limit_removes_programs_first() {
        let entries = [
            entry("lib-old", 10, NOW - 10 * DAY),
            entry("bin-new", 30, NOW - 2 * DAY),
            entry("used", 10, NOW - 10 * DAY),
        ];
        let checkouts = [
            checkout(CheckoutState::Idle, NOW - 2 * DAY, &["lib-old", "bin-new"]),
            checkout(CheckoutState::InUse, NOW, &["used"]),
        ];
        let p = plan(&entries, &checkouts, Some(20), None, NOW);
        assert_eq!(p.remove_other, ["bin-new"]);
    }

    #[cfg(unix)]
    #[test]
    fn an_external_disk_mounted_again_is_the_same_volume() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let build_dir = dir.path().join("work/target");
        fs::create_dir_all(&build_dir).unwrap();
        let state = |build_dir: &Path| {
            let used = CheckoutUse {
                build_dir: build_dir.to_string_lossy().into_owned(),
                last_build: NOW,
                volume: Some(fs::metadata(dir.path()).unwrap().dev() + 1),
                ..CheckoutUse::default()
            };
            checkout_state(&used, dir.path(), NOW, None)
        };
        assert_eq!(state(&build_dir), CheckoutState::InUse);
        fs::remove_dir_all(dir.path().join("work")).unwrap();
        assert_eq!(state(&build_dir), CheckoutState::Gone);
        // 离它最近的目录在别的卷上：原来的盘可能只是没挂上
        assert_eq!(state(Path::new("/dev/gone/target")), CheckoutState::Unknown);
    }

    #[test]
    fn a_build_directory_is_idle_once_gc_empties_it() {
        let dir = tempfile::tempdir().unwrap();
        let build_dir = dir.path().join("target");
        fs::create_dir_all(&build_dir).unwrap();
        let state = |ago: u64, max_idle: Option<u64>| {
            let used = CheckoutUse {
                build_dir: build_dir.to_string_lossy().into_owned(),
                last_build: NOW - ago,
                ..CheckoutUse::default()
            };
            checkout_state(&used, dir.path(), NOW, max_idle)
        };
        assert_eq!(state(8 * HOUR, Some(8 * HOUR)), CheckoutState::InUse);
        assert_eq!(state(8 * HOUR + 1, Some(8 * HOUR)), CheckoutState::Idle);
        // 不清空，或者一周以后才清空：还是按一周算
        for max_idle in [None, Some(DEFAULT_MAX_IDLE)] {
            assert_eq!(state(7 * DAY, max_idle), CheckoutState::InUse);
            assert_eq!(state(7 * DAY + 1, max_idle), CheckoutState::Idle);
        }
    }

    #[test]
    fn unknown_checkouts_and_unused_entries_expire() {
        let entries = [
            entry("lost", 10, NOW - 40 * DAY),
            entry("orphan", 10, NOW - 40 * DAY),
            entry("orphan-new", 10, NOW - 2 * DAY),
        ];
        let checkouts = [checkout(CheckoutState::Unknown, NOW - 40 * DAY, &["lost"])];
        let p = plan(&entries, &checkouts, None, None, NOW);
        // 没有登记引用、一个月没用的条目不设上限也回收；登记了的只在超上限时回收
        assert_eq!(p.remove_other, ["orphan"]);
        let p = plan(&entries, &checkouts, Some(10), None, NOW);
        assert_eq!(p.remove_other, ["orphan", "lost"]);
    }

    #[test]
    fn entries_no_build_directory_uses_are_kept_up_to_a_size() {
        let entries = [
            entry("used", 100, NOW - DAY),
            entry("before-edit", 30, NOW - DAY),
            entry("old-lib", 20, NOW - 5 * DAY),
            entry("new-lib", 20, NOW - 2 * DAY),
            entry("bin-new", 40, NOW - 2 * DAY),
        ];
        let mut c = checkout(CheckoutState::InUse, NOW, &["used"]);
        c.used.previous = ["before-edit".to_owned()].into();
        let checkouts = [c];
        // 上一代算在用；没人用的 80 超过 50：程序先走，剩下的还超就删最旧的
        let p = plan(&entries, &checkouts, None, Some(50), NOW);
        assert_eq!(p.remove_other, ["bin-new"]);
        let p = plan(&entries, &checkouts, None, Some(30), NOW);
        assert_eq!(p.remove_other, ["bin-new", "old-lib"]);
        // 默认：在用的八分之一，不少于 256 MiB
        let p = plan(&entries, &checkouts, None, None, NOW);
        assert!(p.remove_other.is_empty());
        assert_eq!(p.spare, SPARE_FLOOR);
    }

    #[test]
    fn entries_only_their_checkout_restores_go_once_it_stops_using_them() {
        let entries = [
            entry("bound-now", 10, NOW - DAY),
            entry("bound-before-edit", 10, NOW - DAY),
            entry("bound-older", 10, NOW - DAY),
            entry("bound-just-stored", 10, NOW - 60),
            entry("shared-older", 10, NOW - DAY),
        ];
        let mut c = checkout(CheckoutState::InUse, NOW, &["bound-now"]);
        c.used.previous = ["bound-before-edit".to_owned()].into();
        // 在用的和上一代留着，刚存进来的留着；没人用的共享条目在额度内留着
        let p = plan(&entries, &[c], None, None, NOW);
        assert_eq!(p.remove_other, ["bound-older"]);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("40GB"), Some(40 << 30));
        assert_eq!(parse_size("1.5 TB"), Some(3 << 39));
        assert_eq!(parse_size("512mb"), Some(512 << 20));
        assert_eq!(parse_size("10"), Some(10));
        assert_eq!(parse_size("ten"), None);
        assert_eq!(parse_max_size("none"), Some(MaxSize::Unlimited));
        assert_eq!(parse_max_size("unlimited"), Some(MaxSize::Unlimited));
        assert_eq!(parse_max_size("auto"), Some(MaxSize::Default));
        assert_eq!(parse_max_size("50GiB"), Some(MaxSize::Bytes(50 << 30)));
        assert_eq!(MaxSize::Default.into_limit(), Some(DEFAULT_MAX_SIZE));
        assert_eq!(MaxSize::Unlimited.into_limit(), None);
        assert_eq!(parse_duration("24h"), Some(Some(DAY)));
        assert_eq!(parse_duration("30d"), Some(Some(30 * DAY)));
        assert_eq!(parse_duration("1.5 h"), Some(Some(HOUR * 3 / 2)));
        assert_eq!(parse_duration("2w"), Some(Some(14 * DAY)));
        assert_eq!(parse_duration("90"), Some(Some(90)));
        assert_eq!(parse_duration("never"), Some(None));
        assert_eq!(parse_duration("soon"), None);
    }

    #[test]
    fn low_disk_evicts_older_projects_while_sparing_recent_ones() {
        let entries = [
            entry("idle-old", 30 << 20, NOW - 10 * DAY),
            entry("active-2d", 40 << 20, NOW - 2 * DAY),
            entry("active-2h", 40 << 20, NOW - 2 * HOUR),
            entry("just-used", 40 << 20, NOW - 60),
        ];
        let checkouts = [
            checkout(CheckoutState::Idle, NOW - 10 * DAY, &["idle-old"]),
            checkout(CheckoutState::InUse, NOW - 2 * DAY, &["active-2d"]),
            checkout(CheckoutState::InUse, NOW - 2 * HOUR, &["active-2h"]),
            checkout(CheckoutState::InUse, NOW - 60, &["just-used"]),
        ];
        // 总容量 1 GiB -> 5% 阈值约 51.2 MiB；当前剩余 10 MiB：
        // 按 LRU 输出全部低磁盘候选（先未保护的 idle-old，再超过 6 小时的 active-2d），
        // 绝不包含 2 小时内活跃的 active-2h 与最近 10 分钟的 just-used
        let disk = DiskSpace {
            free: 10 << 20,
            total: 1 << 30,
        };
        let p = plan_with_disk(&entries, &checkouts, None, None, NOW, Some(disk));
        assert!(p.low_disk);
        assert_eq!(p.low_disk_threshold, Some((1 << 30) / 20));
        assert_eq!(p.remove_low_disk, ["idle-old", "active-2d"]);
    }

    #[test]
    fn live_checkout_cache_protects_revived_checkout_undo_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let build_dir = dir.path().join("work/target");
        fs::create_dir_all(&build_dir).unwrap();

        let mut used = CheckoutUse {
            build_dir: build_dir.to_string_lossy().into_owned(),
            last_build: NOW - 2 * DAY,
            changed_at: NOW - 30,
            entries: ["e-cur".to_owned()].into(),
            previous: ["e-prev".to_owned()].into(),
            base: ["e-base".to_owned()].into(),
            ..CheckoutUse::default()
        };
        let reg_dir = store.root().join("checkouts");
        fs::create_dir_all(&reg_dir).unwrap();
        let reg_file = reg_dir.join("c1.json");
        fs::write(&reg_file, serde_json::to_vec(&used).unwrap()).unwrap();
        let old_time = filetime::FileTime::from_unix_time((NOW - 2 * DAY) as i64, 0);
        filetime::set_file_mtime(&reg_file, old_time).unwrap();

        let mut cache = LiveCheckoutsCache::new(&store, None);
        // 初始 2 天前构建：低磁盘模式下（6 小时窗口）不保护
        assert!(!cache.is_protected("e-prev", NOW, true));
        assert!(!cache.is_protected("e-base", NOW, true));

        // 模拟旧副本在删除前突然恢复构建（刷新登记）：entries / previous / base 全部立刻恢复保护
        used.last_build = NOW - 5;
        let tmp = reg_file.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&used).unwrap()).unwrap();
        fs::rename(&tmp, &reg_file).unwrap();
        let fresh_time = filetime::FileTime::from_unix_time((NOW - 5) as i64, 0);
        filetime::set_file_mtime(&reg_file, fresh_time).unwrap();

        assert!(cache.is_protected("e-cur", NOW, true));
        assert!(cache.is_protected("e-prev", NOW, true));
        assert!(cache.is_protected("e-base", NOW, true));
    }
}
