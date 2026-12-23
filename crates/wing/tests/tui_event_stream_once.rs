//! `spawn_event_stream` 全进程只调一次：第二次调用是编程错误，常开断言必须在**任何**
//! 任务/通道创建之前拒绝它（否则旧 handle 被覆盖、或用上不复位的 EVENT_STOP——症状是
//! 键盘永久哑掉且零日志）。
//!
//! 单独一个集成测试文件 = 单独一个进程（EVENT_TASK / EVENT_STOP 是进程级全局；
//! `#[should_panic]` 的 panic 会污染本进程状态，不能与别的测试共用进程）。

#[cfg(unix)]
mod common;

#[test]
#[should_panic(expected = "spawn_event_stream must run once per process")]
fn a_second_spawn_is_rejected() {
    // Use an isolated input so the reader thread cannot consume the test runner's keys.
    #[cfg(unix)]
    unsafe {
        let (_, slave) = common::pty::openpty_pair();
        assert_eq!(libc::dup2(slave, 0), 0);
    }
    let _first = wing::tui::spawn_event_stream();
    let _second = wing::tui::spawn_event_stream();
}
