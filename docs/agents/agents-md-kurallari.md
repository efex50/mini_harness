# `AGENTS.md` Bilgi Ekleme Kuralları

> Ana kurallar: [`AGENTS.md`](../../AGENTS.md) · Diğer parçalar: [orkestrasyon.md](orkestrasyon.md), [backend-tuzaklari.md](backend-tuzaklari.md), [genisletme-tarifleri.md](genisletme-tarifleri.md)

`AGENTS.md` her ajan oturumunda baştan sona context'e yüklenir; her bayt her oturumda token harcar. Bu yüzden çekirdek kısa tutulur, ayrıntı linkli parça dosyalarına (`docs/agents/<parça>.md`) gider.

## Çekirdekte (`AGENTS.md`) ne kalır

- Proje haritası ve doküman giriş noktaları (§1).
- Her oturumda geçerli **bağlayıcı kurallar**: delegasyon, kota/paralellik disiplini, yıkıcı git yasağı (§2).
- **Güvenlik değişmezlerinin tamamı** (§3) — asla parçaya taşınmaz.
- Kod yazarken sık çarpılan kısa derleme/kilitlenme tuzakları (§4).
- Doğrulama kapıları ve canlı kurulum (§5), onay kısıtları (§6).
- Parçalara giden kısa gösterge satırları/tabloları (örn. §7 tarif tablosu).

## Parçaya ne gider

- Yalnızca belirli bir iş türünde lazım olan adım adım tarifler, komut örnekleri, backend/sağlayıcıya özgü ayrıntılar, uzun açıklamalar.
- Ölçüt: "Her oturumda okunmazsa bir ajan güvenlik ya da doğruluk kuralını çiğner mi?" Evet → çekirdek. Hayır → parça + çekirdekte tek satırlık link.

## Kurallar

1. **Boyut:** `AGENTS.md` hedefi ≤ 16 KB; bir parça hedefi ≤ 10 KB. Aşan parça konuya göre yeni parçalara bölünür.
2. **Link:** Her parça çekirdekte en az bir yerden linklenir (`**[docs/agents/x.md](docs/agents/x.md)**`). Çekirdekteki gösterge satırı parçada ne olduğunu bir cümleyle söyler; ajan linke tıklamadan ihtiyacı olup olmadığını anlayabilmeli.
3. **Parçalar birbirine link verebilir.** Her parçanın ilk satırları ana dosyaya ve ilgili parçalara link içerir (`> Ana kurallar: ...`). Döngüsel link sorun değildir; aynı bilgi iki parçada tekrar edilmez, link verilir.
4. **Tek konu:** Bir parça tek bir konuyu kapsar; adı kısa, Türkçe, kebab-case (`docs/agents/<konu>.md`).
5. **Tek doğruluk kaynağı:** Bir bilgi ya çekirdekte ya bir parçada durur; çekirdek özet + link verir, ayrıntıyı tekrarlamaz. Güvenlik değişmezi özeti çekirdekte kalır, parça yalnızca açıklama ekleyebilir.
6. **Bayatlık:** Parçalar `mini_harness docs check` kapsamında değildir; kodla birlikte değişen bir parça (örn. tarifler) aynı commit'te güncellenir. Crate mimari ayrıntısı parçaya değil `crates/<crate>/{ARCHITECTURE,API}.md` / `ARCH.md`'ye yazılır; parça oraya link verir.
7. **Ekleme akışı:** (a) bilginin çekirdek mi parça mı olduğuna yukarıdaki ölçütle karar ver; (b) uygun parça varsa oraya ekle, yoksa yeni parça aç; (c) çekirdekteki göstergeyi/link satırını güncelle; (d) `AGENTS.md` boyutunu kontrol et (`wc -c AGENTS.md`).

## Mevcut parçalar

| Parça | İçerik |
|---|---|
| [orkestrasyon.md](orkestrasyon.md) | `mini_harness` ile Middle Manager / subagent orkestrasyonu: komut örnekleri, kalıcı oturumlar, `message` modları, `inbox`, sandbox sınırlaması |
| [backend-tuzaklari.md](backend-tuzaklari.md) | `CLAUDE_ACP_CMD`, `codex-acp`/`CODEX_HOME`, `bwrap` `$HOME`, `agy acp`, Claude/OpenCode kota uçları |
| [genisletme-tarifleri.md](genisletme-tarifleri.md) | Araç, backend, server op, hesap ailesi, ayar, event, DTO, prompt ekleme tarifleri |
| [agents-md-kurallari.md](agents-md-kurallari.md) | Bu dosya |
