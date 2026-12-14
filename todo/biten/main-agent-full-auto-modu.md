> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# Main Agent `full-auto` (Tam Otomatik) Modu

- **Durum:** tamamlandı
- **Tarih:** 2026-12-12

## Bağlam

`auto-all` / `/yolo` açıkken bile ajan soru sorup duruyordu: ana ajanın `fleet` komutları worker katmanında ayrıca onay kartı açıyordu, `/yolo` 30–240 dk sonra `ask`'a dönüyordu, `provision` / `update_request` / `admin_tokens` her zaman insan istiyordu ve ajan "devam edeyim mi?" diye soruyordu.

## Kullanıcı Kararları

- Ana ajan ve Middle Manager kaynaklı worker onayları otomatik geçer; web/CLI/diğer ajanlar sormaya devam eder.
- Süre sınırı yok; sunucu yeniden başlayınca `ask`'a döner.
- `provision`, `update_request`, `admin_tokens` dahil hiçbir araç sormaz.
- Ajana ve Middle Manager handoff'larına "onay isteme, makul varsayımla ilerle; yalnızca gerçekten takılınca `ask_human`" talimatı eklenir.

## Yapılanlar / Doğrulama

- [x] `MainApprovalMode::FullAuto` (`full-auto`); yalnızca Admin açabilir: Telegram özel DM + step-up (`/mode main full-auto`), HTTP `confirm: "full-auto"`; Web UI ve Neovim dashboard'da tehlike uyarılı seçim.
- [x] Ana ajan ayrı dahili kimlik (`internal:main-agent`); worker `exec:*` onayları sunucunun ürettiği çağrı başına `exec_id`'ye bağlı (worker bu kimliği kullanır), bilinmeyen/sahte/zaman aşımına uğramış kimlikler asla otomatik geçmez.
- [x] G11: insan yazdığında onay seviyesi yazanın seviyesi; açanın Admin seviyesi yalnızca sistem/zamanlanmış turlarda.
- [x] Otomatik onaylar `by: auto:full-auto` + `mode_enabled_by` ile audit'lenir; kapsam onayı yalnızca `apply_scope` başarılıysa "allow" yazılır.
- [x] Önceden var olan hata düzeltildi: Ana ajan dışındaki dahili ajanlar tek token yuvasını paylaştığı için birbirlerinin token'ını geçersiz kılıyordu (sınırlı liste).
- [x] Güvenlik denetimi (designer rolü) 4 bulgu → hepsi düzeltildi. `cargo test --workspace`, Neovim 95/95, `bun run build` yeşil.
