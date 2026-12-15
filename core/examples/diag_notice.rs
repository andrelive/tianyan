//! 运维诊断：检查某个会话的**通知交付水位**与「尚未确认交付」的通知。
//!
//! 用来回答一个问题：「这个会话为什么一直在自动唤醒？」——唤醒判据是
//! `session_meta.notice_cursor` 之后是否还有 `[后台任务`/`[后台命令`/`[后台服务`
//! 前缀的 system 消息（`WorkingSet::has_pending_notice`）。水位若长期落后于库尾，
//! 每轮收尾都会补唤醒一次，症状是「后台任务明明没完成，主会话却一直在被唤醒」。
//!
//! 输出三块：水位与库尾、`seq > notice_cursor` 的消息（标出哪些算通知）、最近的
//! system 消息（看通知都长什么样）。只读打开，可与运行中的服务并用。
//!
//! 用法：`cargo run -p tianyan-core --example diag_notice -- <session_id> [db_path]`
//!
//! 错误一律 `?` 上抛（workspace 把 `unwrap_used` / `expect_used` 设为 warn，
//! `clippy --all-targets -- -D warnings` 会把它升级为错误）。

use rusqlite::OptionalExtension;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let sid = args.get(1).cloned().unwrap_or_default();
    let db = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| r"D:\tianyan\tianyan.db".to_string());
    if sid.is_empty() {
        eprintln!("usage: diag_notice <session_id> [db_path]");
        return Ok(());
    }
    let conn = rusqlite::Connection::open(&db)?;

    let mut stmt = conn
        .prepare("SELECT COALESCE(notice_cursor, -999) FROM session_meta WHERE session_id = ?1")?;
    let cursor: i64 = stmt
        .query_row([&sid], |r| r.get::<_, i64>(0))
        .optional()?
        .unwrap_or(-999);
    println!("notice_cursor = {cursor}");

    let mut stmt =
        conn.prepare("SELECT COALESCE(MAX(seq), -1) FROM session_messages WHERE session_id = ?1")?;
    let last: i64 = stmt
        .query_row([&sid], |r| r.get::<_, i64>(0))
        .optional()?
        .unwrap_or(-1);
    println!(
        "db_last_seq    = {last}   (cursor 之后还有 {})",
        last - cursor
    );

    let mut stmt = conn.prepare(
        "SELECT seq, role, substr(text, 1, 120), substr(tool_text, 1, 60) \
         FROM session_messages WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT 40",
    )?;
    let rows = stmt.query_map(rusqlite::params![sid, cursor], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    println!("--- seq > notice_cursor 的消息 ---");
    for row in rows {
        let (seq, role, text, tool) = row?;
        let notice = role == "system"
            && (text.starts_with("[后台任务")
                || text.starts_with("[后台命令")
                || text.starts_with("[后台服务"));
        println!(
            "seq={seq} role={role} notice={notice} text={:?} tool={:?}",
            text.replace('\n', "\\n"),
            tool.replace('\n', "\\n")
        );
    }

    let mut stmt = conn.prepare(
        "SELECT seq, role, substr(text, 1, 100) FROM session_messages \
         WHERE session_id = ?1 AND role = 'system' ORDER BY seq DESC LIMIT 15",
    )?;
    let rows = stmt.query_map([&sid], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    println!("--- 最近的 system 消息 ---");
    for row in rows {
        let (seq, role, text) = row?;
        println!("seq={seq} role={role} text={:?}", text.replace('\n', "\\n"));
    }
    Ok(())
}
