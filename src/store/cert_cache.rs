//! 收件人 S/MIME 证书缓存（DESIGN.md §5.1 `cert_cache` 表）。
//!
//! - `email` 统一存小写（写入/查询前都 trim + ASCII 小写）；
//! - 同一 `(email, cert_der)` 只保留一行，重复 upsert 会更新 meta/source/fetched_at；
//! - 存储层不解析 X.509 DER：损坏/非法 DER 可以存入，由 service 层在查找时校验并忽略；
//!   空 email / 空 DER 属于调用方编程错误，返回 [`Error::InvalidInput`]。

use rusqlite::{params, Row};

use super::Store;
use crate::error::{Error, Result};

/// `cert_cache` 的证书元数据列（时间用 ISO-8601 文本，可缺省）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CertCacheMeta {
    pub not_before: Option<String>,
    pub not_after: Option<String>,
    pub subject: Option<String>,
    pub issuer: Option<String>,
}

/// 从 `cert_cache` 读出的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCert {
    pub id: i64,
    pub email: String,
    pub cert_der: Vec<u8>,
    pub not_before: Option<String>,
    pub not_after: Option<String>,
    pub subject: Option<String>,
    pub issuer: Option<String>,
    pub source: String,
    pub fetched_at: String,
}

impl Store {
    /// 写入/更新缓存中的一张证书（按 `(email, cert_der)` 幂等）。
    pub fn upsert_cert_cache(
        &self,
        email: &str,
        cert_der: &[u8],
        meta: &CertCacheMeta,
        source: &str,
        fetched_at: &str,
    ) -> Result<()> {
        let email = normalize_cache_email(email)?;
        if cert_der.is_empty() {
            return Err(Error::InvalidInput(
                "cert_cache certificate DER must not be empty".to_string(),
            ));
        }
        let source = source.trim();
        if source.is_empty() {
            return Err(Error::InvalidInput(
                "cert_cache source must not be empty".to_string(),
            ));
        }
        self.conn.execute(
            "INSERT INTO cert_cache
                 (email, cert_der, not_before, not_after, subject, issuer, source, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(email, cert_der) DO UPDATE SET
                 not_before = excluded.not_before,
                 not_after = excluded.not_after,
                 subject = excluded.subject,
                 issuer = excluded.issuer,
                 source = excluded.source,
                 fetched_at = excluded.fetched_at",
            params![
                email,
                cert_der,
                meta.not_before,
                meta.not_after,
                meta.subject,
                meta.issuer,
                source,
                fetched_at
            ],
        )?;
        Ok(())
    }

    /// 查询某地址的缓存证书（大小写不敏感；按写入顺序返回）。
    pub fn cert_cache_for_email(&self, email: &str) -> Result<Vec<CachedCert>> {
        let email = normalize_cache_email(email)?;
        let mut stmt = self.conn.prepare(
            "SELECT id, email, cert_der, not_before, not_after, subject, issuer, source, fetched_at
             FROM cert_cache
             WHERE email = ?1
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![email], cached_cert_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 列出全部缓存证书（按 email、id 排序）。
    #[cfg(test)]
    pub fn list_cert_cache(&self) -> Result<Vec<CachedCert>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, email, cert_der, not_before, not_after, subject, issuer, source, fetched_at
             FROM cert_cache
             ORDER BY email ASC, id ASC",
        )?;
        let rows = stmt.query_map([], cached_cert_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 清除某地址的全部缓存证书，返回删除的行数。
    #[cfg(test)]
    pub fn clear_cert_cache(&self, email: &str) -> Result<usize> {
        let email = normalize_cache_email(email)?;
        let deleted = self
            .conn
            .execute("DELETE FROM cert_cache WHERE email = ?1", params![email])?;
        Ok(deleted)
    }
}

fn normalize_cache_email(email: &str) -> Result<String> {
    let normalized = email.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(Error::InvalidInput(
            "cert_cache email must not be empty".to_string(),
        ));
    }
    Ok(normalized)
}

fn cached_cert_from_row(row: &Row<'_>) -> rusqlite::Result<CachedCert> {
    Ok(CachedCert {
        id: row.get(0)?,
        email: row.get(1)?,
        cert_der: row.get(2)?,
        not_before: row.get(3)?,
        not_after: row.get(4)?,
        subject: row.get(5)?,
        issuer: row.get(6)?,
        source: row.get(7)?,
        fetched_at: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        store: Store,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-cert-cache-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = fs::remove_dir_all(&dir);
            let store = Store::open(&dir.join("eas.db")).expect("open store");
            Self { dir, store }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn meta(not_after: &str, subject: &str) -> CertCacheMeta {
        CertCacheMeta {
            not_before: Some("2025-01-01T00:00:00Z".to_string()),
            not_after: Some(not_after.to_string()),
            subject: Some(subject.to_string()),
            issuer: Some("CN=Test CA".to_string()),
        }
    }

    #[test]
    fn upsert_is_idempotent_and_updates_metadata_and_source() {
        let db = TempDb::new("upsert");
        let der = vec![0x30, 0x82, 0x01, 0x02];
        db.store
            .upsert_cert_cache(
                " Alice@Example.COM ",
                &der,
                &meta("2030-01-01T00:00:00Z", "CN=Alice"),
                "gal",
                "2026-12-22T00:00:00Z",
            )
            .unwrap();
        db.store
            .upsert_cert_cache(
                "alice@example.com",
                &der,
                &meta("2031-01-01T00:00:00Z", "CN=Alice Updated"),
                "manual",
                "2026-12-23T00:00:00Z",
            )
            .unwrap();

        let rows = db.store.cert_cache_for_email("ALICE@EXAMPLE.COM").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].email, "alice@example.com");
        assert_eq!(rows[0].cert_der, der);
        assert_eq!(rows[0].not_after.as_deref(), Some("2031-01-01T00:00:00Z"));
        assert_eq!(rows[0].subject.as_deref(), Some("CN=Alice Updated"));
        assert_eq!(rows[0].source, "manual");
        assert_eq!(rows[0].fetched_at, "2026-12-23T00:00:00Z");
    }

    #[test]
    fn stores_multiple_certs_per_email_and_lists_and_clears() {
        let db = TempDb::new("multi");
        let first = vec![0x30, 0x01];
        let second = vec![0x30, 0x02];
        db.store
            .upsert_cert_cache(
                "alice@example.com",
                &first,
                &meta("2030-01-01T00:00:00Z", "CN=Alice 1"),
                "gal",
                "2026-12-22T00:00:00Z",
            )
            .unwrap();
        db.store
            .upsert_cert_cache(
                "alice@example.com",
                &second,
                &meta("2031-01-01T00:00:00Z", "CN=Alice 2"),
                "signed_mail",
                "2026-12-22T00:00:00Z",
            )
            .unwrap();
        db.store
            .upsert_cert_cache(
                "bob@example.com",
                &first,
                &meta("2030-01-01T00:00:00Z", "CN=Bob"),
                "manual",
                "2026-12-22T00:00:00Z",
            )
            .unwrap();

        let alice = db.store.cert_cache_for_email("alice@example.com").unwrap();
        assert_eq!(alice.len(), 2);
        assert_eq!(alice[0].cert_der, first);
        assert_eq!(alice[1].cert_der, second);
        assert_eq!(alice[1].source, "signed_mail");

        let all = db.store.list_cert_cache().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].email, "alice@example.com");
        assert_eq!(all[2].email, "bob@example.com");

        assert_eq!(db.store.clear_cert_cache("alice@example.com").unwrap(), 2);
        assert!(db
            .store
            .cert_cache_for_email("alice@example.com")
            .unwrap()
            .is_empty());
        assert_eq!(db.store.list_cert_cache().unwrap().len(), 1);
    }

    #[test]
    fn corrupt_der_is_stored_and_returned_verbatim_without_validation() {
        let db = TempDb::new("corrupt");
        let corrupt = b"not a der certificate".to_vec();
        db.store
            .upsert_cert_cache(
                "alice@example.com",
                &corrupt,
                &CertCacheMeta::default(),
                "gal",
                "2026-12-22T00:00:00Z",
            )
            .unwrap();
        let rows = db.store.cert_cache_for_email("alice@example.com").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cert_der, corrupt);
        assert!(rows[0].subject.is_none());
    }

    #[test]
    fn rejects_empty_email_empty_der_and_empty_source() {
        let db = TempDb::new("invalid");
        let der = vec![0x30, 0x01];
        assert!(matches!(
            db.store
                .upsert_cert_cache("   ", &der, &CertCacheMeta::default(), "gal", "t"),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            db.store
                .upsert_cert_cache("a@example.com", &[], &CertCacheMeta::default(), "gal", "t"),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            db.store
                .upsert_cert_cache("a@example.com", &der, &CertCacheMeta::default(), "  ", "t"),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            db.store.cert_cache_for_email(" "),
            Err(Error::InvalidInput(_))
        ));
    }
}
