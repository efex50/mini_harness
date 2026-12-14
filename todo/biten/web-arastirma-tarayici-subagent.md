> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Web Araştırma & Tarayıcı Subagent'ı (`web_search` / `web_fetch` / `browser` + `research` rolü)

- **Durum:** tamamlandı
- **Tarih:** 2026-12-09

## Bağlam

Projelerdeki Middle Manager ve subagent'lar için hızlı arama/okuma (`web_search` DDG/SearXNG + `web_fetch` SSRF-pinned HTTPS) ve opsiyonel izole rootless Podman Chromium tarayıcı (`browser` MCP aracı + `record_clip` + UDS egress proxy + peer-UID 403 + `:Z` SELinux dizin bağlama + aksiyon öncesi CAPTCHA kilidi).

## Yapılacaklar / Doğrulama

- [x] Wave 1 (`harness-core`): `web_search` ve SSRF-pinned HTTPS `web_fetch` altyapısı.
- [x] `contrib/browser/` (`Containerfile` + `driver.mjs`): rootless Podman Chromium tarayıcı sürücüsü ve UDS egress proxy desteği.
- [x] Wave 2 (`harness-agent` + `research` rolü + `EscalationKind::Browser`): `browser` MCP aracı, `record_clip`, CAPTCHA kilidi ve `research` rol entegrasyonu.
- **Doğrulama:** Opus güvenlik denetimindeki tüm bulgular (H1, H2, M1–M5) giderildi; `cargo fmt/check` ve birim/entegrasyon testleri ile doğrulandı.
