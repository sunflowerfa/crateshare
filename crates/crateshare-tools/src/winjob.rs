//! The job object `warm` runs in on Windows.
//!
//! On Unix, the rustc `warm` starts inherits the locks `warm` holds, so they
//! stay held until rustc and what it started end, even if `warm` is killed.
//! On Windows a lock belongs to the process that took it, and is released
//! when that process ends. There `warm` puts itself in a job object that
//! kills every process in it once its last handle is closed, which happens
//! when `warm` ends, killed or not: nothing rustc started outlives the locks.
//! The job also tells when they are all gone, and ends them when a build
//! asks `warm` to stop.

use std::io;
use std::mem;
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, TerminateProcess,
};

struct Job(HANDLE);

// SAFETY: a job handle may be used from any thread.
unsafe impl Send for Job {}
// SAFETY: as above; the handle is only read.
unsafe impl Sync for Job {}

/// Its handle is never closed: the process ending closes it, which ends
/// what is still in the job.
static JOB: OnceLock<Job> = OnceLock::new();

/// Puts this process in a new job object that kills every process in it once
/// its last handle is closed. The processes started from then on are in it.
pub fn enter() -> io::Result<()> {
    if JOB.get().is_some() {
        return Ok(());
    }
    // SAFETY: Win32 calls on a job made here and on the current process.
    unsafe {
        let job = CreateJobObjectW(ptr::null(), ptr::null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            mem::size_of_val(&info) as u32,
        );
        if set == 0 || AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            let e = io::Error::last_os_error();
            // 还没有进程在里面，关掉不会结束任何进程
            CloseHandle(job);
            return Err(e);
        }
        let _ = JOB.set(Job(job));
    }
    Ok(())
}

/// The processes in the job, this one included.
fn active(job: &Job) -> Option<u32> {
    // SAFETY: the out buffer is a local of the size given.
    unsafe {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = mem::zeroed();
        let ok = QueryInformationJobObject(
            job.0,
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            mem::size_of_val(&info) as u32,
            ptr::null_mut(),
        );
        (ok != 0).then_some(info.ActiveProcesses)
    }
}

/// Whether every process this one started has ended, waiting up to `wait`.
pub fn others_gone(wait: Duration) -> bool {
    let Some(job) = JOB.get() else {
        return false;
    };
    let end = Instant::now() + wait;
    loop {
        match active(job) {
            Some(n) if n <= 1 => return true,
            Some(_) => {}
            None => return false,
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Ends every other process in the job, those started meanwhile too;
/// whether they are all gone within `wait`.
pub fn end_others(wait: Duration) -> bool {
    let Some(job) = JOB.get() else {
        return false;
    };
    // SAFETY: no requirement.
    let me = unsafe { GetCurrentProcessId() };
    let end = Instant::now() + wait;
    loop {
        match active(job) {
            Some(n) if n <= 1 => return true,
            Some(_) => {}
            None => return false,
        }
        for pid in ids(job) {
            if pid != me {
                terminate(job, pid);
            }
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The ids of the processes in the job, as many as fit in the list asked.
fn ids(job: &Job) -> Vec<u32> {
    const MAX: usize = 1024;
    // 按 usize 分配保证对齐；头部两个 u32 之后是进程号数组
    let mut buf = vec![0usize; MAX + 2];
    let len = (buf.len() * mem::size_of::<usize>()) as u32;
    let base = buf.as_mut_ptr().cast::<u8>();
    // SAFETY: the buffer is as long as said, aligned for the list, and read
    // only as far as the count the call wrote.
    unsafe {
        // 进程比列表放得下的多时调用失败，但已写入的部分照样可用
        QueryInformationJobObject(
            job.0,
            JobObjectBasicProcessIdList,
            base.cast(),
            len,
            ptr::null_mut(),
        );
        let head = base.cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        let n = ((*head).NumberOfProcessIdsInList as usize).min(MAX);
        let list = base
            .add(mem::offset_of!(
                JOBOBJECT_BASIC_PROCESS_ID_LIST,
                ProcessIdList
            ))
            .cast::<usize>();
        (0..n).map(|i| *list.add(i) as u32).collect()
    }
}

/// Ends process `pid` if it is in the job.
fn terminate(job: &Job, pid: u32) {
    // SAFETY: Win32 calls on a handle opened here and closed before return.
    unsafe {
        let process = OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        if process.is_null() {
            return;
        }
        // 拿着句柄期间进程号不会给别的进程用：确认还在这个作业里再结束它
        let mut inside = 0;
        if IsProcessInJob(process, job.0, &mut inside) != 0 && inside != 0 {
            TerminateProcess(process, 1);
        }
        CloseHandle(process);
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    const CHILD: &str = "__CRATESHARE_WINJOB_TEST_CHILD";
    const NAME: &str = "winjob::tests::processes_end_with_the_one_that_entered_the_job";

    /// A process that runs for a minute unless ended.
    fn long_running() -> Command {
        let mut ping = Command::new("ping");
        ping.args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        ping
    }

    /// Whether process `pid` ends within `wait`.
    fn ends_within(pid: u32, wait: Duration) -> bool {
        // SAFETY: Win32 calls on a handle opened here and closed before return.
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if process.is_null() {
                return true;
            }
            let ended = WaitForSingleObject(process, wait.as_millis() as u32) == WAIT_OBJECT_0;
            CloseHandle(process);
            ended
        }
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "tells this test run as its own child"
    )]
    fn processes_end_with_the_one_that_entered_the_job() {
        // 进作业对象改的是整个进程：在自己另起的一个测试进程里做，不影响同时跑的别的测试
        if std::env::var_os(CHILD).is_none() {
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            // libtest 先打出「test 名字 ... 」不换行，子进程的输出接在同一行后面
            let pid: u32 = stdout
                .split("PID=")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .expect("the child names the process it left running")
                .parse()
                .unwrap();
            // 子测试进程没结束它就退出了：作业对象的最后一个句柄随之关闭，它应被结束
            assert!(ends_within(pid, Duration::from_secs(10)));
            return;
        }
        super::enter().unwrap();
        assert!(super::others_gone(Duration::ZERO));
        let mut first = long_running().spawn().unwrap();
        assert!(!super::others_gone(Duration::from_millis(300)));
        assert!(super::end_others(Duration::from_secs(5)));
        first.wait().unwrap();
        assert!(super::others_gone(Duration::ZERO));
        let second = long_running().spawn().unwrap();
        println!("PID={}", second.id());
        std::process::exit(0);
    }
}
