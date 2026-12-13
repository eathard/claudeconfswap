//! 测试专用工具：把 home 目录指向临时目录，避免测试改写真实配置。
//!
//! 为什么不能只靠 `std::env::set_var("HOME")`：
//!
//! 1. 环境变量是**进程全局**的。libtest 默认多线程并行，36 核机器上几十个测试
//!    同时改 `HOME`，A 测试刚设好就被 B 测试改掉——实测 67 个测试并行时
//!    大面积随机失败，每次失败的集合都不一样，单线程却全过。
//! 2. Windows 上 `dirs::home_dir()` 走 `SHGetKnownFolderPath(FOLDERID_Profile)`，
//!    **完全不读环境变量**。用 `HOME` 隔离在 Windows 上彻底失效，
//!    测试会直接改写用户真实的 `~/.claude/settings.json`。
//!
//! 所以这里用「进程内 override + 全局串行锁」：
//! `TestHome` 存活期间独占锁，所有需要 home 的测试自动串行；
//! 生产代码只在 `#[cfg(test)]` 下才会读这个 override。

#![cfg(test)]

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

/// 串行锁：保证同一时刻只有一个测试在使用 home override。
static SERIAL: Mutex<()> = Mutex::new(());

/// 进程内 home 覆盖值。
static HOME_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 供 `store::home_dir()` 读取的当前覆盖值。
pub fn home_override() -> Option<PathBuf> {
    HOME_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 一个隔离的临时 home 目录。Drop 时自动清理目录并释放串行锁。
///
/// 通过 `Deref<Target = PathBuf>` 暴露路径，因此 `home.join(...)`、
/// `home.exists()` 这类原有写法不用改。
pub struct TestHome {
    base: PathBuf,
    /// 锁守卫。字段按声明顺序 drop，放在末尾以确保目录清理先于锁释放。
    _guard: MutexGuard<'static, ()>,
}

impl TestHome {
    /// 以 `name` 为标识创建独立的临时 home。同一进程内 `name` 唯一即可。
    pub fn new(name: &str) -> Self {
        // 某个测试 panic 会让锁中毒，但目录本身仍然可用——
        // 继续执行而不是让后续测试级联失败。
        let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());

        let base = std::env::temp_dir().join(format!("ccs_test_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("创建临时 home 目录失败");

        *HOME_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = Some(base.clone());
        Self { base, _guard: guard }
    }
}

impl std::ops::Deref for TestHome {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.base
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        *HOME_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = None;

        // 个别测试会把子目录设成只读来制造写入失败。
        // 这里先放开权限，否则 remove_dir_all 会失败并留下垃圾目录。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.base, std::fs::Permissions::from_mode(0o700));
        }

        let _ = std::fs::remove_dir_all(&self.base);
    }
}
