# İsteğe Bağlı Küçük Takip İşleri (Düşük Öncelik) — `ONAYSIZ BAŞLAMA`

- **Durum:** fikir — `ONAYSIZ BAŞLAMA`
- **Tarih:** 2026-12-09

> **⚠️ ONAYSIZ BAŞLAMA:** Bu madde yalnızca mimari fikir/not olarak kaydedilmiştir. **Kullanıcı açıkça onay vermeden hiçbir şekilde tasarım, kodlama veya bağımlılık ekleme işlemine başlanmayacaktır.**

## Bağlam

Düşük öncelikli isteğe bağlı takip işleri ve küçük entegrasyon fikirleri.

## Yapılacaklar / Tasarım Notları (Yalnızca Onay Sonrası)

- [ ] **Skill UI Kısayolları:** Web `SkillsView.vue`, REPL/nvim `/skills` ve `serve skills` CLI alt komutları *(HTTP API `GET/PUT/DELETE /api/main/skills` ve `/api/projects/:id/skills` aktif)*.
- [ ] **Google Drive Köprüsü (`ToolGroup::Drive`):** Tek `folder_id` kilitli yükleme/okuma, `redact_secrets`, herkese açık link için zorunlu insan onayı.
