//! 全局单实例（GUI 窗口层）。
//!
//! ## 背景
//!
//! 之前只有 server 层单实例（ADR-051 `ensure_server` 复用）：第二次点程序 =
//! 第二个 GUI 进程 + 复用同一 server + **又开一个窗口**（用户实测）。用户裁决
//! （2026-12-15）：
//!
//! - 粒度＝**全局**（不分数据目录）；
//! - 唤起＝**命名事件**（已有实例收到信号后自己 `tray::show_main_window()`）；
//! - 旁路＝**系统参数**（`--new-instance` / `TIANYAN_GUI_NEW_INSTANCE=1`；自动化端口
//!   `TIANYAN_GUI_AUTOMATION_PORT` 也旁路——回归脚本起隐藏实例时不能抢用户日常实例）；
//! - 同时启动的**竞态一并治理**（`CreateMutexW` 的 `ERROR_ALREADY_EXISTS` 是原子的）。
//!
//! ## 机制
//!
//! - `Local\TianyanGuiSingleInstance` 命名互斥量：「是不是已有实例」的原子判定；
//! - `Local\TianyanGuiActivate` 命名事件（auto-reset）：新实例 `SetEvent`，首实例的
//!   等待线程被唤醒 → `tray::show_main_window()`（纯 Win32，任何线程可调，与
//!   `hotkey.rs` 同一条路子：不依赖 GPUI 主线程）。
//! - 两个对象的句柄由首实例持有到进程退出（[`InstanceLock`] 在 `main` 里保持存活；
//!   进程即使崩了，Windows 也会关闭句柄、名字随之释放）。
//!
//! `unsafe` 只在本文件的 Win32 边界（建/开命名对象、等待）。

use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, INFINITE,
    SYNCHRONIZATION_ACCESS_RIGHTS,
};

const MUTEX_NAME: &str = "Local\\TianyanGuiSingleInstance";
const EVENT_NAME: &str = "Local\\TianyanGuiActivate";

/// `OpenEventW` 的访问权：改状态 + 等待（`EVENT_MODIFY_STATE | SYNCHRONIZE`）。
const EVENT_ACCESS: u32 = 0x0002 | 0x0010_0000;

/// 单实例判定的结果。
pub enum Claim {
    /// 本进程可继续启动窗口（首实例的 [`InstanceLock`] 应活到进程退出；旁路时为
    /// `None`——旁路实例不持有互斥量、不监听激活事件）。
    Proceed(Option<InstanceLock>),
    /// 已有实例子在运行（本进程**已**给它发了唤起信号）——调用方应直接退出。
    AlreadyRunning,
}

/// 首实例持有的命名互斥量句柄（drop = 释放「单实例」身份）。
pub struct InstanceLock {
    mutex: HANDLE,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // SAFETY: 句柄来自成功的 `CreateMutexW`，且只在这里关闭一次。
        unsafe {
            let _ = CloseHandle(self.mutex);
        }
    }
}

/// 全局单实例判定：首实例 → 建事件 + 起激活等待线程；已有实例 → 发唤起信号后
/// 返回 [`Claim::AlreadyRunning`]。
pub fn claim() -> Claim {
    claim_named(MUTEX_NAME, EVENT_NAME)
}

fn claim_named(mutex_name: &str, event_name: &str) -> Claim {
    if bypass_requested() {
        return Claim::Proceed(None);
    }
    let name = wide(mutex_name);
    // SAFETY: 标准 Win32 调用；`name` 在调用期间有效（本函数栈上）。
    let mutex = match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
        Ok(h) => h,
        Err(e) => {
            // 互斥量都建不出来（权限/资源异常）→ 不拦：宁可多开也不要起不来
            tracing::warn!("单实例互斥量创建失败（跳过单实例判定）：{e}");
            return Claim::Proceed(None);
        }
    };
    // 新建成功（非 ERROR_ALREADY_EXISTS）才是首实例；返回句柄非空时 GetLastError
    // 才承载「同名对象已存在」这条信息（Windows 文档的标准语义）。
    // SAFETY: 刚刚的 `CreateMutexW` 返回非空，last error 未被其它调用改写。
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already {
        // 对象归首实例所有（它持有句柄）；自己这份关掉即可。
        // SAFETY: 句柄刚由 `CreateMutexW` 返回，只关一次。
        unsafe {
            let _ = CloseHandle(mutex);
        }
        activate_existing(event_name);
        return Claim::AlreadyRunning;
    }
    spawn_activator(event_name);
    Claim::Proceed(Some(InstanceLock { mutex }))
}

/// 旁路：显式要求「拉起新实例」的**系统参数**，或自动化测试通道。
///
/// - 命令行 `--new-instance`；
/// - 环境变量 `TIANYAN_GUI_NEW_INSTANCE=1`（truthy：`1`/`true`/`yes`）；
/// - 自动化端口 `TIANYAN_GUI_AUTOMATION_PORT` 已设（`scripts/` 里的回归脚本会起
///   隐藏实例——它们不能因为用户日常开着天演就被单实例拦掉）。
fn bypass_requested() -> bool {
    if std::env::args().any(|a| a == "--new-instance") {
        return true;
    }
    let truthy = |v: Option<std::ffi::OsString>| {
        v.map(|s| {
            matches!(
                s.to_string_lossy().trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false)
    };
    if truthy(std::env::var_os("TIANYAN_GUI_NEW_INSTANCE")) {
        return true;
    }
    std::env::var_os("TIANYAN_GUI_AUTOMATION_PORT")
        .map(|v| !v.to_string_lossy().trim().is_empty())
        .unwrap_or(false)
}

/// 已有实例正在运行：`OpenEventW` + `SetEvent` 通知它把主窗口亮出来。
///
/// 首实例可能刚起步（还没建好事件）——等最多 1 秒；拿不到也**直接退出**，
/// 不新开窗口（宁可不亮，也不多开）。
fn activate_existing(event_name: &str) {
    let name = wide(event_name);
    for _ in 0..20 {
        // SAFETY: 标准 Win32 调用；`name` 在调用期间有效。
        match unsafe {
            OpenEventW(
                SYNCHRONIZATION_ACCESS_RIGHTS(EVENT_ACCESS),
                false,
                PCWSTR(name.as_ptr()),
            )
        } {
            Ok(ev) => {
                // SAFETY: 句柄由 `OpenEventW` 返回，`SetEvent` 后立即关闭。
                unsafe {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
                return;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    tracing::warn!("已有实例在运行，但 1 秒内没等到它的激活事件——本进程退出，不新开窗口");
}

/// 首实例：建命名事件（auto-reset）+ 起等待线程。
fn spawn_activator(event_name: &str) {
    let name = wide(event_name);
    // SAFETY: 标准 Win32 调用；手动 reset=false 让它每次 SetEvent 只唤醒一次等待。
    let ev = match unsafe { CreateEventW(None, false, false, PCWSTR(name.as_ptr())) } {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("单实例激活事件创建失败（第二个实例将唤不起本窗口）：{e}");
            return;
        }
    };
    // HANDLE 是裸指针 newtype（不 Send）→ 用 isize 跨线程传。
    let raw = ev.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("tianyan-activate".to_string())
        .spawn(move || {
            // SAFETY: 句柄由本模块创建、进程存活期间不关闭（线程与进程同生共死）。
            let event = HANDLE(raw as *mut std::ffi::c_void);
            loop {
                // SAFETY: 同上；阻塞等待下一次 `SetEvent`。
                let w = unsafe { WaitForSingleObject(event, INFINITE) };
                if w != WAIT_OBJECT_0 {
                    break;
                }
                show_with_retry();
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("激活等待线程启动失败：{e}");
    }
}

/// 把主窗口亮出来（含「隐藏在托盘」的情形）。
///
/// 首实例可能还在建窗口（同时启动竞态 / 用户正好在启动过程中双击了第二次）——
/// 最多重试 3 秒，直到窗口真的可见。
fn show_with_retry() {
    for _ in 0..30 {
        crate::tray::show_main_window();
        if crate::tray::is_main_window_visible() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    // 显式导入（不要 `use super::*`：bin crate 的 glob 会把整棵模块树拉进来，
    // `#[test]` 宏展开撞 `recursion_limit`——main.rs 的 send_slot_tests 有同样告诫）。
    use super::{claim_named, Claim};

    /// 判别：第二次 claim 必须报 AlreadyRunning（`CreateMutexW` 的
    /// `ERROR_ALREADY_EXISTS` 是原子的）——这就是「同时启动竞态」的治理：
    /// 两个进程同时建同名互斥量只有一个成功。
    ///
    /// 名字带进程号：避免与**用户正开着的天演**（正式名）撞名，否则日常开着
    /// 应用跑 `cargo test` 会假红。
    #[test]
    fn second_claim_reports_already_running() {
        let tag = std::process::id();
        let mutex = format!("Local\\TianyanGuiSingleInstanceTest-{tag}");
        let event = format!("Local\\TianyanGuiActivateTest-{tag}");

        let first = claim_named(&mutex, &event);
        let Claim::Proceed(guard) = first else {
            panic!("第一次 claim 应为 Proceed");
        };
        assert!(guard.is_some(), "非旁路的首实例应持有互斥量 guard");

        let second = claim_named(&mutex, &event);
        assert!(
            matches!(second, Claim::AlreadyRunning),
            "第二次 claim 必须是 AlreadyRunning"
        );
    }
}
