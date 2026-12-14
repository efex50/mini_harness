> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# MainAgent Bilgi Bankası & İndeksli Proje Wiki / Arama Motoru

- **Durum:** tamamlandı
- **Tarih:** 2026-12-11

## Bağlam

Middle Manager'ların proje mimarisini, çalışma şeklini ve tarih/sürüm (`git_sha`) bazlı değişiklik özetlerini kalıcı bilgi deposuna kaydetmesi; `MainAgent`'ın Middle Manager'ı uyandırmadan bu depodan anında cevap verebilmesi ve auto-compact sırasında bağlam/karar kaybının en aza indirilmesi.

## Yapılacaklar / Doğrulama

- [x] **İndeksli Wiki & Parçalama:** `crates/server/src/knowledge/{mod,store,chunk,bootstrap,sanitize}.rs` ile proje başına hiyerarşik/indeksli wiki (`index`, `get`, `upsert`, `delete`, `refresh`) ve `architecture.md` / `crates/*/architecture.md` önyükleme taraması; boyut sınırına göre parçalama ve LRU evict.
- [x] **FTS5 Arama & Metadata Filtreleri:** Sıfır ekstra servis/RAM gerektiren **SQLite FTS5 (BM25)** arama + `project_id` ve `kind` metadata filtreleri (`KnowledgeStore::search_filtered`, `knowledge(action="search")`).
- [x] **Handoff Beslemesi & Güvenlik:** Biten `handoff` raporlarının otomatik tarihli indekslenmesi (`MainAgentHub::ingest_handoff_to_kb`), indeksleme öncesi zorunlu `redact_secrets`, boyut/sayfa kotaları ve `MainAgent`'a dönerken `<data source="knowledge">` + case-insensitive `</data` kaçışı.
- **Doğrulama:** `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo test --offline -p server` (knowledge, main_agent) ile doğrulandı.
