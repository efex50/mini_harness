# ADR: Server SQL Veri Deposu ve Versiyonlu Şema Migrasyonu

- **Durum:** Kabul edildi
- **Tarih:** 2026-12-10
- **Kapsam:** `crates/server` (`crates/server/src/db.rs` ve `crates/server/src/db/*.rs`)

---

## 1. Bağlam

Sunucu durumları (`projects.json`, `telegram/chat_targets.json`, `telegram/acl.json`, `main_agent/schedules.json`, `main_agent/handoffs/*.json`, `tokens.json`) daha önce bağımsız düz JSON dosyaları olarak tutuluyordu. Bu yapı:
- Çoklu varlık güncellemelerinde atomik transaction eksikliklerine,
- Yeni alan eklendiğinde veya veri modeli değiştiğinde sürüm yükseltmeleri arasında uyumsuzluk / veri kaybı riskine,
- `audit.jsonl` üzerinde filtrelenmiş geçmiş sorgularında doğrusal tarama maliyetine

yol açıyordu.

---

## 2. Motor Seçimi: SQLite (`rusqlite 0.32.1`) vs Turso (`libsql`)

| Kriter | SQLite (`rusqlite 0.32.1`, `bundled`) | Turso (`libsql`) |
|---|---|---|
| Harici servis / daemon | Yok (tek gömülü C kütüphanesi) | Yerel modda yok; replika modunda uzak sunucu gerekir |
| Bağımlılık yüzeyi & derleme | Tek crate (`bundled` SQLite 3.46+), düşük sürüm riski | Daha ağır async/HTTP/replication bağımlılık ağacı |
| Etkileşim modeli | Senkron `Mutex<Connection>` + WAL (`busy_timeout = 5000`) | Async + yerel/uzak replikasyon karmaşıklığı |
| Mevcut store mimarisiyle uyum | Mevcut tüm store'lar senkron (`Mutex` altında kısa yazmalar) | Async arayüz veya köprü gerektirir |
| Dosya izinleri & symlink sertleştirme | Tek `.db` + `-wal`/`-shm` üzerinde doğrudan `0600` ve `O_NOFOLLOW` kontrolü | Ek replika/WAL meta dosyaları ve ağ yüzeyi |

**Karar:** `crates/server` içinde **SQLite (`rusqlite = { version = "0.32.1", features = ["bundled"] }`)** seçildi.
- `SQLITE_OPEN_READ_WRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NO_MUTEX` bayrakları kullanılır (`SQLITE_OPEN_URI` kapalıdır).
- Başlangıç pragma ayarları:
  - `PRAGMA journal_mode = WAL;`
  - `PRAGMA synchronous = NORMAL;`
  - `PRAGMA foreign_keys = ON;`
  - `PRAGMA busy_timeout = 5000;`
- **Katı İzolasyon:** `rusqlite` yalnızca `crates/server/Cargo.toml` içinde tanımlıdır. `crates/worker`, `crates/worker-lite` ve `crates/harness-core` hiçbir SQL bağımlılığı almaz.

---

## 3. Şema ve Versiyonlu Migrasyon (`crates/server/src/db/migrations.rs`)

- Migrasyon geçmişi `schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL)` tablosunda tutulur.
- İleri yönlüdür; şema versiyonu ikili dosyanın desteklediği `LATEST_VERSION` değerinden büyükse açılış **fail-closed** reddedilir (downgrade yasak).
- **Yükseltme Öncesi Otomatik Yedek:** `current_version > 0 && current_version < target_version` durumunda, migrasyon transaction'ı başlamadan önce `PRAGMA wal_checkpoint(TRUNCATE)` çalıştırılır ve `0700` geçici alt dizinde `VACUUM INTO` ile tutarlı bir anlık görüntü alınıp `0600` izniyle atomik olarak `<db_path>.v<current_version>.bak` yoluna taşınır.

### `v1` Çekirdek Tabloları
- `projects`: Proje tanımları, `manager_session_id`, `workflow_default`, `manager_json`, `permission_json`, `escape_json`.
- `chat_targets`: Telegram sohbet/konu -> `Main` veya `Project` yönlendirmeleri (`target_key` PK).
- `telegram_acl_state`: Dinamik Telegram ACL durumu (`id = 1` tekil satır, `chats_json`, `users_json`).
- `schedules`: Main Agent tekil/yinelenen zamanlanmış görevleri (`next_fire_unix`, `interval_secs`, `level`).
- `handoffs`: Aktif ve tamamlanmış iş akışı handoff kayıtları (`state`, `workflow_state_json`, `outcome_json`, `asks_json`, `outstanding_json`, `origin_json`).
- `tokens`: Yönetilen fleet/admin token kayıtları (`secret_hash` SHA-256 özeti; düz metin `mht_*` gizleri **asla** saklanmaz).
- `audit_index`: `audit.jsonl` için indekslenmiş sorgu tablosu (`UNIQUE(seq, ts_ms, action)`).
- `import_markers`: Alan bazlı tek seferlik JSON içe aktarım işaretçileri.
- `accounts_mirror`: İsteğe bağlı salt-okunur hesap meta veri aynası (giz/kimlik bilgisi yok).

### `v2` İkincil İndeksler & Meta Tablosu
- `idx_audit_ts` (`audit_index(ts_ms DESC, seq DESC)`)
- `idx_audit_action` (`audit_index(action, outcome)`)
- `idx_handoffs_state` (`handoffs(state, updated_at)`)
- `idx_schedules_next_run` (`schedules(next_fire_unix)`)
- `schema_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)` (`schema_version = '2'`)

---

## 4. Tek Seferlik Kayıpsız JSON → SQLite İçe Aktarımı (`crates/server/src/db/import.rs`)

Sunucu açılışında (`FleetState::try_new`), kalıcı veri dizini (`token_store_path`) yapılandırılmışsa `<data>/mini_harness.db` açılır ve `import_legacy_json` çalıştırılır:
1. Kapsam: `projects.json`, `telegram/chat_targets.json`, `telegram/acl.json`, `main_agent/schedules.json`, `main_agent/handoffs/*.json` / `handoffs.json`, `tokens.json`.
2. Her alan kendi `TransactionBehavior::Immediate` transaction'ında `import_markers` kontrolünden geçer (idempotent).
3. Transaction commit edildikten **sonra** sunucu sahipliğindeki kaynak JSON dosyaları `<file>.migrated.bak` (`0600`) olarak yeniden adlandırılır.
4. **İnsan-only Sınır (`accounts/registry.json`):** `<data>/accounts` dizini insan dışı aktörlere kapalıdır. `accounts_registry` açıkça sağlandığında bile yalnızca salt-okunur `accounts_mirror` güncellenir; kaynak `registry.json` **asla** değiştirilmez veya yeniden adlandırılmaz.

---

## 5. Dosya Güvenliği Değişmezleri (`0600` / `0700` & Symlink Reddi)

- Üst veri dizini Unix üzerinde `0700` modunda tutulur (sahip dışına kapalı; sticky `/tmp` dizinlerine dokunulmaz).
- `.db`, `-wal`, `-shm`, `.v<N>.bak` ve `.migrated.bak` dosyalarının tamamı Unix üzerinde `0600` modunda zorlanır.
- DB yolu, üst dizini, WAL/SHM yan dosyaları, yedek dosyaları ve içe aktarılan tüm JSON dosyalarında `symlink_metadata` + `O_NOFOLLOW` ile symlink takibi reddedilir.
- `telegram/acl.json` ve `tokens.json` içe aktarımında mevcut `0600` ve UID sahipliği denetimi fail-closed korunur.
- `TokenStoreInner`, `CliTokenEntry` ve `PersistedStore` görünürlükleri `pub(super)` sınırında kalır; doğrulama `constant_time_eq` kullanmaya devam eder.
- `audit.jsonl` append-only birincil denetim dosyası olarak kalır; `audit_index` buna ek olarak indekslenmiş sorguları (`AuditLog::query_indexed`, `GET /api/audit`) hızlandırır.
