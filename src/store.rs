use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;
use std::sync::Mutex;

/// 当前 schema 版本（写进 SQLite PRAGMA user_version；doctor 用来判定库是否落后/超前）
pub const SCHEMA_VERSION: i64 = 5;

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS messages (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                session    TEXT NOT NULL,
                role       TEXT NOT NULL,
                content    TEXT NOT NULL,
                ts         INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session, id);

            CREATE TABLE IF NOT EXISTS memories (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                content TEXT NOT NULL,
                ts      INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS summaries (
                session  TEXT PRIMARY KEY,
                text     TEXT NOT NULL,
                upto_id  INTEGER NOT NULL,
                ts       INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS cron (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                cron    TEXT NOT NULL,
                prompt  TEXT NOT NULL,
                target  TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                script  TEXT NOT NULL DEFAULT '',
                selfheal INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS approve_allow (
                tool    TEXT PRIMARY KEY,
                ts      INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS approve_rule_allow (
                key     TEXT PRIMARY KEY,
                reason  TEXT NOT NULL,
                ts      INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS session_ctx (
                session TEXT PRIMARY KEY,
                prompt_tokens INTEGER NOT NULL,
                ts INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS session_flags (
                session TEXT NOT NULL,
                flag    TEXT NOT NULL,
                ts      INTEGER NOT NULL,
                PRIMARY KEY (session, flag)
            );

            CREATE TABLE IF NOT EXISTS goals (
                session    TEXT PRIMARY KEY,
                text       TEXT NOT NULL,
                state      TEXT NOT NULL DEFAULT 'active',  -- active|paused|blocked|complete
                rounds     INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS usage (
                day        TEXT NOT NULL,
                session    TEXT NOT NULL,
                prompt     INTEGER NOT NULL DEFAULT 0,
                completion INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(day, session)
            );
            CREATE TABLE IF NOT EXISTS bg_jobs (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                session    TEXT NOT NULL,
                cmd        TEXT NOT NULL,
                pid        INTEGER NOT NULL DEFAULT 0,
                log        TEXT NOT NULL,
                rc         TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS tool_calls (
                id             INTEGER PRIMARY KEY AUTOINCREMENT,
                session        TEXT NOT NULL,
                call_id        TEXT NOT NULL DEFAULT '',
                tool           TEXT NOT NULL,
                args_hash      TEXT NOT NULL DEFAULT '',
                args_preview   TEXT NOT NULL DEFAULT '',
                approval       TEXT NOT NULL DEFAULT 'none',
                state          TEXT NOT NULL DEFAULT 'running',  -- running|done|failed|interrupted
                ok             INTEGER NOT NULL DEFAULT 0,
                dur_ms         INTEGER NOT NULL DEFAULT 0,
                result_preview TEXT NOT NULL DEFAULT '',
                created_at     INTEGER NOT NULL,
                updated_at     INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS subagents (
                id         TEXT PRIMARY KEY,
                session    TEXT NOT NULL,
                goal       TEXT NOT NULL,
                context    TEXT NOT NULL DEFAULT '',
                schema     TEXT NOT NULL DEFAULT '',
                state      TEXT NOT NULL DEFAULT 'running',  -- running|done|failed|stopped
                result     TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            "#,
        )?;
        // 旧库迁移：cron 表补 last_run 列（已存在则忽略错误）
        let _ = conn.execute("ALTER TABLE cron ADD COLUMN last_run INTEGER NOT NULL DEFAULT 0", []);
        // 旧库迁移：补跑机制上线（2026-12）——last_run 语义改为“上次触发分钟”，
        // last_run=0 的行（含新建未跑的）回填为当前分钟，避免把历史命中当积压一次性补爆
        let _ = conn.execute(
            "UPDATE cron SET last_run=?1 WHERE last_run=0",
            [crate::cron::minute_key()],
        );
        // 旧库迁移：cron 表补 script 列（可选：定时先跑 <data_dir>/scripts/<name>，stdout 拼进 prompt）
        let _ = conn.execute("ALTER TABLE cron ADD COLUMN script TEXT NOT NULL DEFAULT ''", []);
        // v5：cron.selfheal（自愈模式：系统提示注入自愈合同 + 工具白名单门禁）
        let _ = conn.execute("ALTER TABLE cron ADD COLUMN selfheal INTEGER NOT NULL DEFAULT 0", []);
        // 旧库迁移：memories 表补 store 列（memory=助手笔记 / user=用户画像；已存在则忽略错误）
        let _ = conn.execute(
            "ALTER TABLE memories ADD COLUMN store TEXT NOT NULL DEFAULT 'memory'",
            [],
        );
        // 历史消息 FTS5 全文检索（trigram：中文与任意子串 ≥3 字符可搜；v4 起）
        let old_ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0);
        conn.execute_batch(
            r#"
            CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                content,
                content='messages', content_rowid='id',
                tokenize='trigram'
            );
            CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content) VALUES('delete', old.id, old.content);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE OF content ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content) VALUES('delete', old.id, old.content);
                INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
            END;
            "#,
        )?;
        if old_ver < 4 {
            // 老库首建 FTS：从 messages 重建索引（空库/新库也无害）
            let _ = conn.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('rebuild');");
        }
        // busy_timeout：多进程（网关 + CLI）短暂争用时等一等而不是立刻 database is locked
        let _ = conn.execute_batch("PRAGMA busy_timeout=5000;");
        // schema 版本戳（幂等迁移全部跑完后盖上当前版本）
        let _ = conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"));
        Ok(Store { conn: Mutex::new(conn) })
    }

    /// 库头里的 schema 版本（PRAGMA user_version）
    pub fn user_version(&self) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    /// PRAGMA integrity_check（正常返回 "ok"）
    pub fn integrity_check(&self) -> Result<String> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare("PRAGMA integrity_check")?;
        let rows: Vec<String> = st
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows.join("; "))
    }

    /// VACUUM：回收已释放页还给文件系统（独占，需无其它写者）
    pub fn vacuum(&self) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute_batch("VACUUM")?;
        Ok(())
    }

    /// (page_count, page_size, freelist_count) 字节信息，用于体检 bloat
    pub fn page_stats(&self) -> Result<(i64, i64, i64)> {
        let c = self.conn.lock().unwrap();
        let pc: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let ps: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let fl: i64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        Ok((pc, ps, fl))
    }

    pub fn add_message(&self, session: &str, role: &str, content: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO messages(session, role, content, ts) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![session, role, content, now()],
        )?;
        Ok(())
    }

    /// 整个会话的全部消息（按 id 升序；id, role, content, ts）
    pub fn all_messages(&self, session: &str) -> Result<Vec<(i64, String, String, i64)>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, role, content, ts FROM messages WHERE session=?1 ORDER BY id ASC",
        )?;
        let rows = st.query_map(rusqlite::params![session], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 最近 N 条（按时间正序返回）
    #[allow(dead_code)]
    pub fn history(&self, session: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT role, content FROM messages WHERE session=?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map(rusqlite::params![session, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows.into_iter().rev().collect())
    }

    pub fn add_memory(&self, content: &str, store: &str) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO memories(content, ts, store) VALUES (?1, ?2, ?3)",
            rusqlite::params![content, now(), store],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// 某 store 下的全部记忆内容（按 id）
    pub fn memories(&self, store: &str) -> Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT content FROM memories WHERE store=?1 ORDER BY id")?;
        let rows: Vec<String> = stmt
            .query_map([store], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// 某 store 下的 (id, 内容)
    pub fn memories_with_ids(&self, store: &str) -> Result<Vec<(i64, String)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT id, content FROM memories WHERE store=?1 ORDER BY id")?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([store], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// 全部记忆 (id, 内容, store)（CLI 查看用）
    pub fn memories_all(&self) -> Result<Vec<(i64, String, String)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT id, content, store FROM memories ORDER BY id")?;
        let rows: Vec<(i64, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// 改一条记忆的内容（patch_memory 用）；返回原内容（不存在返回 None）
    pub fn update_memory_content(&self, id: i64, content: &str) -> Result<Option<String>> {
        let c = self.conn.lock().unwrap();
        let old: Option<String> = c
            .query_row("SELECT content FROM memories WHERE id=?1", [id], |r| r.get(0))
            .ok();
        if old.is_some() {
            c.execute(
                "UPDATE memories SET content=?1 WHERE id=?2",
                rusqlite::params![content, id],
            )?;
        }
        Ok(old)
    }

    /// 挪一条记忆到另一个 store；返回 (原内容, 原store)（不存在返回 None）
    pub fn move_memory_store(&self, id: i64, store: &str) -> Result<Option<(String, String)>> {
        let c = self.conn.lock().unwrap();
        let old: Option<(String, String)> = c
            .query_row("SELECT content, store FROM memories WHERE id=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .ok();
        if old.is_some() {
            c.execute(
                "UPDATE memories SET store=?1 WHERE id=?2",
                rusqlite::params![store, id],
            )?;
        }
        Ok(old)
    }

    /// 按 id 删一条记忆，返回被删内容（不存在返回 None）
    pub fn delete_memory_id(&self, id: i64) -> Result<Option<String>> {
        let c = self.conn.lock().unwrap();
        let content: Option<String> = c
            .query_row("SELECT content FROM memories WHERE id=?1", [id], |r| r.get(0))
            .ok();
        if content.is_some() {
            c.execute("DELETE FROM memories WHERE id=?1", [id])?;
        }
        Ok(content)
    }

    /// 按子串删记忆（content 包含 frag）；store=None 搜全部 store。返回被删的 (id, content)
    pub fn delete_memories_like(
        &self,
        store: Option<&str>,
        frag: &str,
    ) -> Result<Vec<(i64, String)>> {
        let c = self.conn.lock().unwrap();
        let rows: Vec<(i64, String)> = match store {
            Some(s) => {
                let mut stmt = c.prepare(
                    "SELECT id, content FROM memories WHERE store=?1 AND instr(content, ?2) > 0",
                )?;
                let v: Vec<(i64, String)> = stmt
                    .query_map(rusqlite::params![s, frag], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                v
            }
            None => {
                let mut stmt =
                    c.prepare("SELECT id, content FROM memories WHERE instr(content, ?1) > 0")?;
                let v: Vec<(i64, String)> = stmt
                    .query_map([frag], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                v
            }
        };
        for (id, _) in &rows {
            c.execute("DELETE FROM memories WHERE id=?1", [id])?;
        }
        Ok(rows)
    }

    // ---------- 上下文压缩支持 ----------

    /// 某 session 在 after_id 之后的消息（含 id），按时间正序
    pub fn history_since(
        &self,
        session: &str,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<(i64, String, String)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT id, role, content FROM messages WHERE session=?1 AND id>?2 \
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows: Vec<(i64, String, String)> = stmt
            .query_map(rusqlite::params![session, after_id, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows.into_iter().rev().collect())
    }

    /// 本会话最后一条消息的时间戳（unix 秒）；无消息 → None
    pub fn last_message_ts(&self, session: &str) -> Result<Option<i64>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT MAX(ts) FROM messages WHERE session=?1")?;
        let row: Option<i64> = stmt
            .query_row(rusqlite::params![session], |r| r.get(0))
            .ok()
            .flatten();
        Ok(row)
    }

    /// 时间驱动上下文清理（学 Claude Code microCompact）：把本会话较早的 tool 结果消息内容清成占位符，
    /// 只保留最近 `keep` 条（按 id 倒序）。已清过的和本就很短的不动。返回清理条数。
    pub fn clear_old_tool_messages(&self, session: &str, keep: usize) -> Result<usize> {
        const PLACEHOLDER: &str = "[旧的工具结果已清理（会话长时间空闲后清空，节省上下文）]";
        let c = self.conn.lock().unwrap();
        let keep_ids: Vec<i64> = {
            let mut stmt = c.prepare(
                "SELECT id FROM messages WHERE session=?1 AND role='tool' ORDER BY id DESC LIMIT ?2",
            )?;
            let rows: Vec<i64> = stmt
                .query_map(rusqlite::params![session, keep as i64], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let mut sql = format!(
            "UPDATE messages SET content=?1 WHERE session=?2 AND role='tool' \
             AND content <> '{}' AND content NOT LIKE '[旧的工具结果已清理%'",
            PLACEHOLDER
        );
        if !keep_ids.is_empty() {
            let list = keep_ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
            sql.push_str(&format!(" AND id NOT IN ({list})"));
        }
        let n = c.execute(&sql, rusqlite::params![PLACEHOLDER, session])?;
        Ok(n)
    }

    /// 会话级开关（flag）：置位/清除
    pub fn set_flag(&self, session: &str, flag: &str, on: bool) -> Result<()> {
        let c = self.conn.lock().unwrap();
        if on {
            c.execute(
                "INSERT OR REPLACE INTO session_flags(session, flag, ts) VALUES (?1,?2,?3)",
                rusqlite::params![session, flag, now()],
            )?;
        } else {
            c.execute(
                "DELETE FROM session_flags WHERE session=?1 AND flag=?2",
                rusqlite::params![session, flag],
            )?;
        }
        Ok(())
    }

    // ---- /goal 持久目标（学 dsh goal）----

    /// (text, state, rounds, updated_at)
    pub fn goal_get(&self, session: &str) -> Result<Option<(String, String, i64, i64)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT text, state, rounds, updated_at FROM goals WHERE session=?1 LIMIT 1",
        )?;
        let r = stmt
            .query_row(rusqlite::params![session], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
            })
            .ok();
        Ok(r)
    }

    /// 设定/覆盖目标：state=active，rounds 清零
    pub fn goal_set(&self, session: &str, text: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO goals(session, text, state, rounds, updated_at) VALUES (?1,?2,'active',0,?3)
             ON CONFLICT(session) DO UPDATE SET text=excluded.text, state='active', rounds=0, updated_at=excluded.updated_at",
            rusqlite::params![session, text, now()],
        )?;
        Ok(())
    }

    pub fn goal_set_state(&self, session: &str, state: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE goals SET state=?2, updated_at=?3 WHERE session=?1",
            rusqlite::params![session, state, now()],
        )?;
        Ok(())
    }

    /// 轮数 +1（原子），返回新轮数
    pub fn goal_bump_round(&self, session: &str) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE goals SET rounds=rounds+1, updated_at=?2 WHERE session=?1",
            rusqlite::params![session, now()],
        )?;
        let n: i64 = c.query_row(
            "SELECT rounds FROM goals WHERE session=?1",
            rusqlite::params![session],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    pub fn goal_clear(&self, session: &str) -> Result<usize> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM goals WHERE session=?1", rusqlite::params![session])?;
        Ok(n)
    }

    /// 全部目标 (session, text, state, rounds)（测试/诊断用）
    pub fn goal_list(&self) -> Result<Vec<(String, String, String, i64)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT session, text, state, rounds FROM goals ORDER BY session")?;
        let rows: Vec<(String, String, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    pub fn get_flag(&self, session: &str, flag: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT 1 FROM session_flags WHERE session=?1 AND flag=?2 LIMIT 1")?;
        let found: Option<i64> = stmt
            .query_row(rusqlite::params![session, flag], |r| r.get(0))
            .ok();
        Ok(found.is_some())
    }

    /// 清空某个记忆库（autoDream 整理时先用；旧内容写备份在上层做）
    pub fn clear_memories(&self, store: &str) -> Result<usize> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM memories WHERE store=?1", rusqlite::params![store])?;
        Ok(n)
    }

    pub fn summary(&self, session: &str) -> Result<Option<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT text FROM summaries WHERE session=?1")?;
        let row = stmt
            .query_row(rusqlite::params![session], |r| r.get::<_, String>(0))
            .ok();
        Ok(row)
    }

    pub fn summary_upto(&self, session: &str) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT upto_id FROM summaries WHERE session=?1")?;
        let v: i64 = stmt
            .query_row(rusqlite::params![session], |r| r.get(0))
            .unwrap_or(0);
        Ok(v)
    }

    pub fn set_summary(&self, session: &str, text: &str, upto_id: i64) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO summaries(session, text, upto_id, ts) VALUES (?1,?2,?3,?4) \
             ON CONFLICT(session) DO UPDATE SET text=?2, upto_id=?3, ts=?4",
            rusqlite::params![session, text, upto_id, now()],
        )?;
        Ok(())
    }

    // ---------- 审批「始终允许」白名单 ----------

    pub fn approve_allow_add(&self, tool: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO approve_allow(tool, ts) VALUES (?1, ?2)",
            rusqlite::params![tool, now()],
        )?;
        Ok(())
    }

    pub fn approve_allow_remove(&self, tool: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("DELETE FROM approve_allow WHERE tool=?1", [tool])? > 0)
    }

    pub fn approve_allow_list(&self) -> Result<Vec<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT tool FROM approve_allow ORDER BY tool")?;
        let rows: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    pub fn approve_is_allowed(&self, tool: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM approve_allow WHERE tool=?1",
                [tool],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(n > 0)
    }

    /// 白名单 TTL 过期判断（对齐 Hermes allowlist TTL）：ts 早于 now − ttl_days×86400 即过期；
    /// ttl_days None/0 = 永不过期；ts<=0 视为不过期
    pub fn allowlist_expired(ts: i64, ttl_days: Option<u64>) -> bool {
        match ttl_days {
            Some(d) if d > 0 && ts > 0 => now().saturating_sub(ts) > (d as i64) * 86_400,
            _ => false,
        }
    }

    /// 带 TTL 的工具白名单检查（过期条目视为不在白名单）
    pub fn approve_is_allowed_ttl(&self, tool: &str, ttl_days: Option<u64>) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        let ts: Option<i64> = c
            .query_row("SELECT ts FROM approve_allow WHERE tool=?1", [tool], |r| r.get(0))
            .ok();
        Ok(ts.map(|t| !Self::allowlist_expired(t, ttl_days)).unwrap_or(false))
    }

    /// 带 TTL 的规则白名单检查（过期条目视为不在白名单）
    pub fn approve_rule_is_allowed_ttl(&self, key: &str, ttl_days: Option<u64>) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        let ts: Option<i64> = c
            .query_row("SELECT ts FROM approve_rule_allow WHERE key=?1", [key], |r| r.get(0))
            .ok();
        Ok(ts.map(|t| !Self::allowlist_expired(t, ttl_days)).unwrap_or(false))
    }

    // ---------- 审批「始终允许」规则白名单（key = tool|归一化原因；对齐 Hermes permanent_allowlist） ----------

    pub fn approve_rule_add(&self, key: &str, reason: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO approve_rule_allow(key, reason, ts) VALUES (?1, ?2, ?3)",
            rusqlite::params![key, reason, now()],
        )?;
        Ok(())
    }

    pub fn approve_rule_is_allowed(&self, key: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM approve_rule_allow WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(n > 0)
    }

    pub fn approve_rule_remove(&self, key: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("DELETE FROM approve_rule_allow WHERE key=?1", [key])? > 0)
    }

    /// 列出规则白名单：(key, reason, ts)
    pub fn approve_rule_list(&self) -> Result<Vec<(String, String, i64)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT key, reason, ts FROM approve_rule_allow ORDER BY key")?;
        let rows: Vec<(String, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    // ---------- 定时任务（cron） ----------

    pub fn cron_add(&self, expr: &str, prompt: &str, target: &str, script: &str) -> Result<i64> {
        self.cron_add_ex(expr, prompt, target, script, false)
    }

    /// 同 cron_add，可指定 selfheal（自愈模式）
    pub fn cron_add_ex(&self, expr: &str, prompt: &str, target: &str, script: &str, selfheal: bool) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        // last_run 初始化为创建时刻：新任务只对“创建之后”的命中负责，不补跑创建前的历史命中
        c.execute(
            "INSERT INTO cron(cron, prompt, target, enabled, last_run, script, selfheal) VALUES (?1,?2,?3,1,?4,?5,?6)",
            rusqlite::params![expr, prompt, target, crate::cron::minute_key(), script, selfheal as i64],
        )?;
        Ok(c.last_insert_rowid())
    }

    pub fn cron_list(&self) -> Result<Vec<CronRow>> {
        let c = self.conn.lock().unwrap();
        let mut stmt =
            c.prepare("SELECT id, cron, prompt, target, enabled, last_run, script, selfheal FROM cron ORDER BY id")?;
        let rows: Vec<CronRow> = stmt
            .query_map([], |r| {
                Ok(CronRow {
                    id: r.get(0)?,
                    cron: r.get(1)?,
                    prompt: r.get(2)?,
                    target: r.get(3)?,
                    enabled: r.get::<_, i64>(4)? != 0,
                    last_run: r.get(5)?,
                    script: r.get(6)?,
                    selfheal: r.get::<_, i64>(7)? != 0,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    pub fn cron_remove(&self, id: i64) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("DELETE FROM cron WHERE id=?1", [id])? > 0)
    }

    pub fn cron_set_enabled(&self, id: i64, enabled: bool) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute(
            "UPDATE cron SET enabled=?2 WHERE id=?1",
            rusqlite::params![id, enabled as i64],
        )? > 0)
    }

    /// 取出到点或错过后该补跑的任务（latest-only catch-up）：
    /// enabled && 目标前缀匹配 && 该任务在 (last_run, now_min] 内存在命中（取最近一次）。
    /// 返回 (row, 应触发的那次命中分钟)。准点触发与补跑走同一条判定。
    pub fn cron_due(&self, now_min: i64, target_prefix: &str) -> Result<Vec<(CronRow, i64)>> {
        Ok(self
            .cron_list()?
            .into_iter()
            .filter(|r| r.enabled && r.target.starts_with(target_prefix))
            .filter_map(|r| {
                crate::cron::prev_due_after(&r.cron, now_min, r.last_run).map(|due| (r, due))
            })
            .collect())
    }

    pub fn cron_mark_run(&self, id: i64, minute_key: i64) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE cron SET last_run=?2 WHERE id=?1",
            rusqlite::params![id, minute_key],
        )?;
        Ok(())
    }

    /// 清空某 session 的对话历史与摘要，返回清掉的 message 条数
    pub fn clear_session(&self, session: &str) -> Result<usize> {
        let c = self.conn.lock().unwrap();
        let n = c.execute("DELETE FROM messages WHERE session=?1", [session])?;
        c.execute("DELETE FROM summaries WHERE session=?1", [session])?;
        Ok(n)
    }

    /// 搜索历史消息（子串匹配，按时间倒序）。session=None 表示全部会话。
    pub fn search_messages(
        &self,
        session: Option<&str>,
        q: &str,
        limit: usize,
    ) -> Result<Vec<(String, i64, String, String, i64)>> {
        let c = self.conn.lock().unwrap();
        let pattern = format!("%{q}%");
        let rows: Vec<(String, i64, String, String, i64)> = match session {
            Some(s) => {
                let mut stmt = c.prepare(
                    "SELECT session, id, role, content, ts FROM messages \
                     WHERE session=?1 AND content LIKE ?2 ORDER BY id DESC LIMIT ?3",
                )?;
                let it = stmt.query_map(rusqlite::params![s, pattern, limit as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?;
                it.collect::<std::result::Result<_, _>>()?
            }
            None => {
                let mut stmt = c.prepare(
                    "SELECT session, id, role, content, ts FROM messages \
                     WHERE content LIKE ?1 ORDER BY id DESC LIMIT ?2",
                )?;
                let it = stmt.query_map(rusqlite::params![pattern, limit as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?;
                it.collect::<std::result::Result<_, _>>()?
            }
        };
        Ok(rows)
    }

    /// FTS5 全文检索（trigram：中文/任意子串 ≥3 字符；bm25 相关度排序）。
    /// session=Some 限定该会话；query 去掉空白后 <3 字符直接空结果（trigram 限制，调用方回退 LIKE）。
    /// 返回 (session, id, role, content, ts)
    pub fn search_messages_fts(
        &self,
        session: Option<&str>,
        q: &str,
        limit: usize,
    ) -> Result<Vec<(String, i64, String, String, i64)>> {
        let q = q.trim();
        if q.chars().count() < 3 {
            return Ok(vec![]);
        }
        let phrase = format!("\"{}\"", q.replace('"', "\"\""));
        let c = self.conn.lock().unwrap();
        let rows: Vec<(String, i64, String, String, i64)> = match session {
            Some(s) => {
                let mut stmt = c.prepare(
                    "SELECT m.session, m.id, m.role, m.content, m.ts \
                     FROM messages_fts f JOIN messages m ON m.id = f.rowid \
                     WHERE messages_fts MATCH ?1 AND m.session = ?2 \
                     ORDER BY bm25(messages_fts) LIMIT ?3",
                )?;
                let it = stmt.query_map(rusqlite::params![phrase, s, limit as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?;
                it.collect::<std::result::Result<_, _>>()?
            }
            None => {
                let mut stmt = c.prepare(
                    "SELECT m.session, m.id, m.role, m.content, m.ts \
                     FROM messages_fts f JOIN messages m ON m.id = f.rowid \
                     WHERE messages_fts MATCH ?1 \
                     ORDER BY bm25(messages_fts) LIMIT ?2",
                )?;
                let it = stmt.query_map(rusqlite::params![phrase, limit as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?;
                it.collect::<std::result::Result<_, _>>()?
            }
        };
        Ok(rows)
    }

    /// 会话内锚点上下文：锚点消息前后各 `window` 条（升序返回）。
    /// 返回 (消息(id, role, content, ts), 锚点前还有几条, 锚点后还有几条)
    pub fn messages_around(
        &self,
        session: &str,
        anchor_id: i64,
        window: usize,
    ) -> Result<(Vec<(i64, String, String, i64)>, i64, i64)> {
        let w = window.clamp(1, 30) as i64;
        let c = self.conn.lock().unwrap();
        let mut before: Vec<(i64, String, String, i64)> = {
            let mut stmt = c.prepare(
                "SELECT id, role, content, ts FROM messages WHERE session=?1 AND id<=?2 \
                 ORDER BY id DESC LIMIT ?3",
            )?;
            let it = stmt.query_map(rusqlite::params![session, anchor_id, w + 1], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            it.collect::<std::result::Result<_, _>>()?
        };
        before.reverse();
        let after: Vec<(i64, String, String, i64)> = {
            let mut stmt = c.prepare(
                "SELECT id, role, content, ts FROM messages WHERE session=?1 AND id>?2 \
                 ORDER BY id ASC LIMIT ?3",
            )?;
            let it = stmt.query_map(rusqlite::params![session, anchor_id, w], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            it.collect::<std::result::Result<_, _>>()?
        };
        let total_before: i64 = c.query_row(
            "SELECT COUNT(*) FROM messages WHERE session=?1 AND id<=?2",
            rusqlite::params![session, anchor_id],
            |r| r.get(0),
        )?;
        let total_after: i64 = c.query_row(
            "SELECT COUNT(*) FROM messages WHERE session=?1 AND id>?2",
            rusqlite::params![session, anchor_id],
            |r| r.get(0),
        )?;
        let rest_before = (total_before - before.len() as i64).max(0);
        let rest_after = (total_after - after.len() as i64).max(0);
        let mut all = before;
        all.extend(after);
        Ok((all, rest_before, rest_after))
    }

    /// 会话最近 limit 条消息（升序）+ 该会话总条数
    pub fn session_recent(
        &self,
        session: &str,
        limit: usize,
    ) -> Result<(Vec<(i64, String, String, i64)>, i64)> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT id, role, content, ts FROM messages WHERE session=?1 \
             ORDER BY id DESC LIMIT ?2",
        )?;
        let mut rows: Vec<(i64, String, String, i64)> = stmt
            .query_map(rusqlite::params![session, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        rows.reverse();
        let total: i64 = c.query_row(
            "SELECT COUNT(*) FROM messages WHERE session=?1",
            rusqlite::params![session],
            |r| r.get(0),
        )?;
        Ok((rows, total))
    }

    // ---------- token 用量统计 ----------

    /// 累计一次模型调用的 usage（按天+会话汇总）
    pub fn add_usage(&self, session: &str, prompt: u64, completion: u64) -> Result<()> {
        let day = today();
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO usage(day, session, prompt, completion) VALUES (?1,?2,?3,?4) \
             ON CONFLICT(day, session) DO UPDATE SET prompt=prompt+?3, completion=completion+?4",
            rusqlite::params![day, session, prompt as i64, completion as i64],
        )?;
        Ok(())
    }

    /// 记录本会话上一次 API 调用的 prompt_tokens（上下文实际占用量；压缩判定用）
    pub fn set_prompt_tokens(&self, session: &str, n: usize) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO session_ctx(session, prompt_tokens, ts) VALUES (?1,?2,?3) \
             ON CONFLICT(session) DO UPDATE SET prompt_tokens=?2, ts=?3",
            rusqlite::params![session, n as i64, now()],
        )?;
        Ok(())
    }

    /// 上一次 API 调用的 prompt_tokens（没有记录=0）
    pub fn prompt_tokens(&self, session: &str) -> Result<usize> {
        let c = self.conn.lock().unwrap();
        let n: Option<i64> = c
            .query_row(
                "SELECT prompt_tokens FROM session_ctx WHERE session=?1",
                rusqlite::params![session],
                |r| r.get(0),
            )
            .ok();
        Ok(n.unwrap_or(0).max(0) as usize)
    }

    /// 用量明细（day, session, prompt, completion），按天倒序
    pub fn usage_rows(&self) -> Result<Vec<(String, String, i64, i64)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT day, session, prompt, completion FROM usage ORDER BY day DESC, session",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// 会话列表：(session, 消息数, 最后时间)
    pub fn session_list(&self) -> Result<Vec<(String, i64, i64)>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT session, COUNT(*), MAX(ts) FROM messages GROUP BY session ORDER BY MAX(ts) DESC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// 撤掉最后一轮：最新的 assistant（或孤立 user）连同其前一条 user 一起删。返回被撤的 user 文本
    pub fn pop_last_exchange(&self, session: &str) -> Result<Option<String>> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare(
            "SELECT id, role, content FROM messages WHERE session=?1 ORDER BY id DESC LIMIT 20",
        )?;
        let rows: Vec<(i64, String, String)> = stmt
            .query_map([session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let mut to_del: Vec<i64> = Vec::new();
        let mut last_user: Option<String> = None;
        for (id, role, content) in rows {
            to_del.push(id);
            if role == "user" {
                last_user = Some(content);
                break;
            }
        }
        let Some(prev) = last_user else {
            return Ok(None);
        };
        for id in to_del {
            c.execute("DELETE FROM messages WHERE id=?1", [id])?;
        }
        Ok(Some(prev))
    }

    /// 某会话消息条数
    pub fn count_messages(&self, session: &str) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM messages WHERE session=?1",
            [session],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// 某会话累计 token 用量：(prompt, completion)
    pub fn usage_for_session(&self, session: &str) -> Result<(i64, i64)> {
        let c = self.conn.lock().unwrap();
        let (p, k): (i64, i64) = c.query_row(
            "SELECT COALESCE(SUM(prompt),0), COALESCE(SUM(completion),0) FROM usage WHERE session=?1",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((p, k))
    }
}

/// 今天的日期 YYYY-MM-DD（用 date 命令拿本地时区）
fn today() -> String {
    std::process::Command::new("date")
        .arg("+%Y-%m-%d")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("d{}", now() / 86400))
}

#[derive(Debug, Clone)]
pub struct CronRow {
    pub id: i64,
    pub cron: String,
    pub prompt: String,
    pub target: String,
    pub enabled: bool,
    pub last_run: i64,
    /// 可选：<data_dir>/scripts/ 下的脚本相对名；触发时先跑它，stdout 拼进 prompt
    pub script: String,
    /// 自愈模式：cron 任务以「自愈合同」运行（注入契约 + 动作白名单门禁 + 要求挂验证任务）
    pub selfheal: bool,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}


/// 持久化的后台任务登记（terminal background=true；服务重启后可恢复追踪）
#[derive(Debug, Clone)]
pub struct BgRow {
    pub id: i64,
    pub session: String,
    pub cmd: String,
    pub pid: i64,
    pub log: String,
    pub rc: String,
    pub created_at: i64,
}

impl Store {
    pub fn bg_add(
        &self,
        session: &str,
        cmd: &str,
        pid: i64,
        log: &str,
        rc: &str,
        created_at: i64,
    ) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO bg_jobs (session, cmd, pid, log, rc, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            rusqlite::params![session, cmd, pid, log, rc, created_at],
        )?;
        Ok(c.last_insert_rowid())
    }

    fn bg_rows(q: &str, arg: &str, conn: &rusqlite::Connection) -> Result<Vec<BgRow>> {
        let mut st = conn.prepare(q)?;
        let rows = st
            .query_map(rusqlite::params![arg], |r| {
                Ok(BgRow {
                    id: r.get(0)?,
                    session: r.get(1)?,
                    cmd: r.get(2)?,
                    pid: r.get(3)?,
                    log: r.get(4)?,
                    rc: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 按 session 前缀列（"qq:" / "wecom:" / "" = 全部）
    pub fn bg_list_prefix(&self, prefix: &str) -> Result<Vec<BgRow>> {
        let c = self.conn.lock().unwrap();
        Self::bg_rows(
            "SELECT id, session, cmd, pid, log, rc, created_at FROM bg_jobs WHERE session LIKE ?1 || '%' ORDER BY id",
            prefix,
            &c,
        )
    }

    /// 按 session 精确列（bg_manage list 用）
    pub fn bg_list_session(&self, session: &str) -> Result<Vec<BgRow>> {
        let c = self.conn.lock().unwrap();
        Self::bg_rows(
            "SELECT id, session, cmd, pid, log, rc, created_at FROM bg_jobs WHERE session = ?1 ORDER BY id",
            session,
            &c,
        )
    }

    pub fn bg_get(&self, id: i64) -> Result<Option<BgRow>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, session, cmd, pid, log, rc, created_at FROM bg_jobs WHERE id = ?1",
        )?;
        let mut it = st.query_map(rusqlite::params![id], |r| {
            Ok(BgRow {
                id: r.get(0)?,
                session: r.get(1)?,
                cmd: r.get(2)?,
                pid: r.get(3)?,
                log: r.get(4)?,
                rc: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        Ok(it.next().transpose()?)
    }

    pub fn bg_remove(&self, id: i64) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("DELETE FROM bg_jobs WHERE id = ?1", rusqlite::params![id])? > 0)
    }

    #[cfg(test)]
    pub fn bg_count(&self) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row("SELECT COUNT(*) FROM bg_jobs", [], |r| r.get(0))?)
    }

    // ---------------- 子代理持久化（重启续跑 / 结果补送） ----------------

    /// 登记一个后台子代理（state=running）
    pub fn sub_add(
        &self,
        id: &str,
        session: &str,
        goal: &str,
        context: &str,
        schema: &str,
    ) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT OR REPLACE INTO subagents(id, session, goal, context, schema, state, result, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,'running','',?6,?6)",
            rusqlite::params![id, session, goal, context, schema, now()],
        )?;
        Ok(())
    }

    /// 子代理结束：写状态（done/failed/stopped）与结果文本
    pub fn sub_finish(&self, id: &str, state: &str, result: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE subagents SET state=?2, result=?3, updated_at=?4 WHERE id=?1",
            rusqlite::params![id, state, result, now()],
        )?;
        Ok(())
    }

    /// 按 session 前缀列子代理记录（重启恢复用）
    pub fn sub_rows_prefix(&self, prefix: &str) -> Result<Vec<SubRow>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, session, goal, context, schema, state, result FROM subagents
             WHERE session LIKE ?1 || '%' ORDER BY created_at, id",
        )?;
        let rows = st
            .query_map(rusqlite::params![prefix], |r| {
                Ok(SubRow {
                    id: r.get(0)?,
                    session: r.get(1)?,
                    goal: r.get(2)?,
                    context: r.get(3)?,
                    schema: r.get(4)?,
                    state: r.get(5)?,
                    result: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 结果已送达用户 → 删登记
    pub fn sub_remove(&self, id: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("DELETE FROM subagents WHERE id = ?1", rusqlite::params![id])? > 0)
    }

    // ---------- 工具调用持久记录（durable call record，抄 opencode：先 running 再落终态）----------

    /// 工具调用开始：插一行 state=running，返回 row id
    pub fn tool_call_start(
        &self,
        session: &str,
        call_id: &str,
        tool: &str,
        args_hash: &str,
        args_preview: &str,
        approval: &str,
    ) -> Result<i64> {
        let c = self.conn.lock().unwrap();
        let t = now();
        c.execute(
            "INSERT INTO tool_calls(session, call_id, tool, args_hash, args_preview, approval, state, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,'running',?7,?7)",
            rusqlite::params![session, call_id, tool, args_hash, args_preview, approval, t],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// 工具调用结束：落终态（ok → done / 否则 failed）+ 时长 + 结果预览
    pub fn tool_call_finish(&self, id: i64, ok: bool, dur_ms: u64, result_preview: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE tool_calls SET state=?2, ok=?3, dur_ms=?4, result_preview=?5, updated_at=?6 WHERE id=?1",
            rusqlite::params![id, if ok { "done" } else { "failed" }, ok as i64, dur_ms as i64, result_preview, now()],
        )?;
        Ok(())
    }

    /// 把该 session 遗留的 running（中断/崩溃的在途调用）标成 interrupted，返回 (tool, args_preview)
    pub fn tool_call_interrupt_running(&self, session: &str) -> Result<Vec<(String, String)>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, tool, args_preview FROM tool_calls WHERE session=?1 AND state='running'",
        )?;
        let rows: Vec<(i64, String, String)> = st
            .query_map(rusqlite::params![session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(st);
        for (id, _, _) in &rows {
            c.execute(
                "UPDATE tool_calls SET state='interrupted', updated_at=?2 WHERE id=?1",
                rusqlite::params![id, now()],
            )?;
        }
        Ok(rows.into_iter().map(|(_, t, p)| (t, p)).collect())
    }

    /// 查该 session 最近的工具调用记录（id, tool, state, ok, approval, args_preview, dur_ms）
    /// 时间窗内的失败工具调用（ok=0，已结束/中断）：(session, tool, state, args_preview, dur_ms)
    /// 供 lessons 草稿复盘聚合用（按 updated_at 倒序，限 limit）
    pub fn tool_calls_failed_since(
        &self,
        since_ts: i64,
        limit: usize,
    ) -> Result<Vec<(String, String, String, String, u64)>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT session, tool, state, args_preview, dur_ms FROM tool_calls
             WHERE created_at >= ?1 AND ok=0 AND state IN ('done','failed','interrupted')
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = st
            .query_map(rusqlite::params![since_ts, limit as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)? as u64,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn tool_calls_recent(&self, session: &str, limit: usize) -> Result<Vec<(String, String, bool, String, String, u64)>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT tool, state, ok, approval, args_preview, dur_ms FROM tool_calls
             WHERE session=?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = st
            .query_map(rusqlite::params![session, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?, r.get(4)?, r.get::<_, i64>(5)? as u64))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

/// 持久化的子代理登记行
#[derive(Debug, Clone)]
pub struct SubRow {
    pub id: String,
    pub session: String,
    pub goal: String,
    pub context: String,
    pub schema: String,
    pub state: String,
    pub result: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(tag: &str) -> (Store, std::path::PathBuf) {
        let p = std::env::temp_dir().join(format!("lyzbot_store_test_{tag}_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        (Store::open(&p).unwrap(), p)
    }

    #[test]
    fn allowlist_ttl_expiry() {
        assert!(!Store::allowlist_expired(0, Some(1))); // ts<=0 = 不过期
        assert!(!Store::allowlist_expired(now(), Some(1)));
        assert!(Store::allowlist_expired(now() - 2 * 86_400, Some(1)));
        assert!(!Store::allowlist_expired(now() - 2 * 86_400, None));
        assert!(!Store::allowlist_expired(now() - 2 * 86_400, Some(0)));
        // 带 TTL 查询：刚加的允许；把 ts 改老后过期
        let (st, p) = tmp_store("ttl");
        st.approve_allow_add("terminal").unwrap();
        st.approve_rule_add("terminal|r1", "r1").unwrap();
        assert!(st.approve_is_allowed_ttl("terminal", Some(30)).unwrap());
        assert!(st.approve_rule_is_allowed_ttl("terminal|r1", Some(30)).unwrap());
        {
            let c = st.conn.lock().unwrap();
            c.execute("UPDATE approve_allow SET ts=?1 WHERE tool='terminal'", [now() - 40 * 86_400]).unwrap();
            c.execute("UPDATE approve_rule_allow SET ts=?1 WHERE key='terminal|r1'", [now() - 40 * 86_400]).unwrap();
        }
        assert!(!st.approve_is_allowed_ttl("terminal", Some(30)).unwrap(), "过期后不再放行");
        assert!(!st.approve_rule_is_allowed_ttl("terminal|r1", Some(30)).unwrap());
        assert!(st.approve_is_allowed_ttl("terminal", None).unwrap(), "无 TTL 仍放行");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn approve_rule_allowlist_roundtrip() {
        let (st, p) = tmp_store("ruleallow");
        let k = crate::approve::rule_key("terminal", "rules.py: 命中危险规则：sudo 提权（命中行：sudo x）");
        assert!(!st.approve_rule_is_allowed(&k).unwrap());
        st.approve_rule_add(&k, "rules.py: 命中危险规则：sudo 提权（命中行：sudo x）").unwrap();
        assert!(st.approve_rule_is_allowed(&k).unwrap());
        // 同规则、不同命中行 → 同一 key，仍命中
        let k2 = crate::approve::rule_key("terminal", "rules.py: 命中危险规则：sudo 提权（命中行：sudo y）");
        assert_eq!(k, k2);
        let list = st.approve_rule_list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, k);
        assert!(st.approve_rule_remove(&k).unwrap());
        assert!(!st.approve_rule_is_allowed(&k).unwrap());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn clear_old_tool_messages_keeps_recent_and_is_idempotent() {
        let (st, p) = tmp_store("clearold");
        st.add_message("s1", "user", "开始").unwrap();
        for i in 0..8 {
            st.add_message("s1", "tool", &format!("工具输出内容 {i} ")).unwrap();
        }
        st.add_message("s2", "tool", "别的会话的工具输出").unwrap();
        let n = st.clear_old_tool_messages("s1", 5).unwrap();
        assert_eq!(n, 3, "8 条保留最近 5 条 → 清 3 条");
        // 再清一次：已清过的不再动
        assert_eq!(st.clear_old_tool_messages("s1", 5).unwrap(), 0);
        // 最近 5 条原文还在；别的会话不受影响
        let hist = st.history_since("s1", 0, 100).unwrap();
        let tools: Vec<&String> = hist.iter().filter(|(_, r, _)| r == "tool").map(|(_, _, c)| c).collect();
        assert!(tools[0].starts_with("[旧的工具结果已清理"), "{:?}", tools[0]);
        assert!(tools[5].contains("工具输出内容 5 "), "{:?}", tools[5]);
        assert_eq!(st.history_since("s2", 0, 10).unwrap()[0].2, "别的会话的工具输出");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn session_flags_set_get() {
        let (st, p) = tmp_store("flags");
        assert!(!st.get_flag("s1", "plan_mode").unwrap());
        st.set_flag("s1", "plan_mode", true).unwrap();
        assert!(st.get_flag("s1", "plan_mode").unwrap());
        assert!(!st.get_flag("s2", "plan_mode").unwrap());
        st.set_flag("s1", "plan_mode", false).unwrap();
        assert!(!st.get_flag("s1", "plan_mode").unwrap());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn pop_last_exchange_and_usage() {
        let (st, p) = tmp_store("pop");
        st.add_message("s1", "user", "问题一").unwrap();
        st.add_message("s1", "assistant", "答案一").unwrap();
        st.add_message("s1", "user", "问题二").unwrap();
        st.add_message("s1", "assistant", "答案二").unwrap();
        let prev = st.pop_last_exchange("s1").unwrap();
        assert_eq!(prev.as_deref(), Some("问题二"));
        assert_eq!(st.count_messages("s1").unwrap(), 2);
        // 再撤一轮
        let prev2 = st.pop_last_exchange("s1").unwrap();
        assert_eq!(prev2.as_deref(), Some("问题一"));
        assert_eq!(st.count_messages("s1").unwrap(), 0);
        // 空会话
        assert_eq!(st.pop_last_exchange("s1").unwrap(), None);
        // usage
        st.add_usage("s1", 100, 20).unwrap();
        st.add_usage("s1", 50, 5).unwrap();
        st.add_usage("s2", 7, 3).unwrap();
        assert_eq!(st.usage_for_session("s1").unwrap(), (150, 25));
        assert_eq!(st.usage_for_session("s2").unwrap(), (7, 3));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn schema_version_and_health_helpers() {
        let (st, p) = tmp_store("ver");
        // 建库即盖当前 schema 版本戳
        assert_eq!(st.user_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(st.integrity_check().unwrap(), "ok");
        let (pc, ps, fl) = st.page_stats().unwrap();
        assert!(pc > 0 && ps >= 512 && fl >= 0);
        // 打开旧库（user_version=0）会被重新盖章
        {
            let c = rusqlite::Connection::open(&p).unwrap();
            c.execute_batch("PRAGMA user_version = 0;").unwrap();
        }
        let st2 = Store::open(&p).unwrap();
        assert_eq!(st2.user_version().unwrap(), SCHEMA_VERSION);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn tool_calls_failed_since_filters_window_and_ok() {
        let dir = std::env::temp_dir().join(format!("lyzbot_tcf_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = Store::open(&dir.join("t.db")).unwrap();
        let id1 = st.tool_call_start("s1", "c1", "terminal", "h1", "{\"command\":\"ls\"}", "none").unwrap();
        st.tool_call_finish(id1, true, 5, "ok").unwrap();
        let id2 = st.tool_call_start("s1", "c2", "terminal", "h2", "{\"command\":\"bad\"}", "none").unwrap();
        st.tool_call_finish(id2, false, 7, "err").unwrap();
        let rows = st.tool_calls_failed_since(0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "terminal");
        assert!(rows[0].3.contains("bad"));
        assert!(st.tool_calls_failed_since(9_999_999_999, 10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_calls_durable_lifecycle() {
        let (st, p) = tmp_store("tc");
        let id1 = st.tool_call_start("s1", "c1", "terminal", "h1", "{\"command\":\"ls\"}", "none").unwrap();
        st.tool_call_finish(id1, true, 12, "file1\nfile2").unwrap();
        // 第二次调用开始后没结束（模拟崩溃/中断）
        let id2 = st.tool_call_start("s1", "c2", "terminal", "h2", "{\"command\":\"rm x\"}", "ask_once").unwrap();
        // 另一个会话不受影响
        let id3 = st.tool_call_start("s2", "c3", "web_fetch", "h3", "{}", "none").unwrap();
        let interrupted = st.tool_call_interrupt_running("s1").unwrap();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].0, "terminal");
        // 再次调用不重复返回
        assert!(st.tool_call_interrupt_running("s1").unwrap().is_empty());
        // 记录查询：s1 两条，最新是 interrupted
        let rows = st.tool_calls_recent("s1", 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, "interrupted");
        assert_eq!(rows[0].2, false);
        assert_eq!(rows[1].1, "done");
        assert_eq!(rows[1].2, true);
        assert_eq!(rows[1].5, 12);
        // s2 的那条仍是 running（会话隔离）
        assert!(st.tool_call_interrupt_running("s2").unwrap().len() == 1);
        let _ = id2; let _ = id3;
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn subagent_rows_lifecycle() {
        let (st, p) = tmp_store("sub");
        st.sub_add("sub-1", "qq:c2c:u1", "统计文件数", "只看 /tmp", r#"{"type":"object"}"#)
            .unwrap();
        st.sub_add("sub-2", "wecom:single:u2", "另一任务", "", "").unwrap();
        let rows = st.sub_rows_prefix("qq:").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "sub-1");
        assert_eq!(rows[0].state, "running");
        assert_eq!(rows[0].context, "只看 /tmp");
        assert_eq!(rows[0].schema, r#"{"type":"object"}"#);
        st.sub_finish("sub-1", "done", "共 3 个文件").unwrap();
        let rows = st.sub_rows_prefix("qq:").unwrap();
        assert_eq!(rows[0].state, "done");
        assert_eq!(rows[0].result, "共 3 个文件");
        assert!(st.sub_remove("sub-1").unwrap());
        assert!(st.sub_rows_prefix("qq:").unwrap().is_empty());
        assert_eq!(st.sub_rows_prefix("").unwrap().len(), 1);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn fts_search_around_and_recent() {
        let (st, p) = tmp_store("fts");
        st.add_message("s1", "user", "我们在讨论白尾鹿线粒体单倍群的问题").unwrap();
        st.add_message("s1", "assistant", "白尾鹿属于Cervidae；先切chrM再比对").unwrap();
        st.add_message("s1", "user", "另一话题：整理家谱数据").unwrap();
        st.add_message("s2", "user", "白尾鹿的样本号是 HRR123").unwrap();
        // FTS5 trigram：中文 ≥3 字命中，按会话过滤，含 id
        let hit = st.search_messages_fts(Some("s1"), "白尾鹿", 10).unwrap();
        assert_eq!(hit.len(), 2, "{hit:?}");
        assert!(hit.iter().all(|(s, _, _, _, _)| s == "s1"));
        assert!(hit.iter().any(|(_, _, _, c, _)| c.contains("单倍群")));
        let all = st.search_messages_fts(None, "白尾鹿", 10).unwrap();
        assert_eq!(all.len(), 3);
        // 短词（<3 字符）FTS 返回空 → 调用方回退 LIKE
        assert!(st.search_messages_fts(None, "白尾", 10).unwrap().is_empty());
        let like = st.search_messages(None, "白尾", 10).unwrap();
        assert_eq!(like.len(), 3);
        // scroll：锚点前后骨架 + 剩余计数
        let allm = st.all_messages("s1").unwrap();
        let anchor = allm[1].0;
        let (rows, before, after) = st.messages_around("s1", anchor, 1).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].0, anchor);
        assert_eq!((before, after), (0, 0));
        // read：最近 N 条 + 总数
        let (recent, total) = st.session_recent("s1", 2).unwrap();
        assert_eq!(total, 3);
        assert_eq!(recent.len(), 2);
        assert!(recent[0].2.contains("Cervidae"));
        // 老库迁移：user_version<4 且已有消息 → 重建索引能搜到
        let p2 = std::env::temp_dir().join(format!("lyzbot_fts_mig_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p2);
        {
            let conn = Connection::open(&p2).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session TEXT NOT NULL, role TEXT NOT NULL, content TEXT NOT NULL, ts INTEGER NOT NULL);
                 INSERT INTO messages(session,role,content,ts) VALUES ('old','user','旧库里的雪豹记录',1);
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }
        let st2 = Store::open(&p2).unwrap();
        assert_eq!(st2.user_version().unwrap(), SCHEMA_VERSION);
        let hits = st2.search_messages_fts(None, "雪豹记录", 5).unwrap();
        assert_eq!(hits.len(), 1, "老库重建后应能搜到: {hits:?}");
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&p2);
    }

    #[test]
    fn cron_selfheal_column_and_migration() {
        let p = std::env::temp_dir().join(format!("lyzbot_cron_selfheal_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        // 旧库（v4，cron 表没有 selfheal 列）→ Store::open 自动 ALTER 加列
        {
            let conn = Connection::open(&p).unwrap();
            conn.execute_batch(
                "CREATE TABLE cron (id INTEGER PRIMARY KEY AUTOINCREMENT, cron TEXT NOT NULL, prompt TEXT NOT NULL, target TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, last_run INTEGER NOT NULL DEFAULT 0, script TEXT NOT NULL DEFAULT '');
                 INSERT INTO cron(cron,prompt,target,enabled,last_run,script) VALUES ('0 9 * * *','旧任务','local',1,0,'');
                 PRAGMA user_version = 4;",
            )
            .unwrap();
        }
        let st = Store::open(&p).unwrap();
        let rows = st.cron_list().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].selfheal, "旧行 selfheal 应默认 false");
        let id = st.cron_add_ex("0 8 * * *", "自愈任务", "local", "", true).unwrap();
        let r = st.cron_list().unwrap().into_iter().find(|x| x.id == id).unwrap();
        assert!(r.selfheal, "cron_add_ex selfheal=true 应落库");
        let id2 = st.cron_add("0 7 * * *", "普通任务", "local", "").unwrap();
        assert!(!st.cron_list().unwrap().into_iter().find(|x| x.id == id2).unwrap().selfheal);
        let _ = std::fs::remove_file(&p);
    }
}
