# TODO

> Son güncelleme: 2026-12-03 (`feat/nvim-repl-ui`). Yalnızca açık işler tutulur; tamamlanan maddelerin ayrıntıları git geçmişindedir.

## Neovim UI & Bridge

- [ ] `wire_op` (`crates/client/src/nvim_bridge.rs`): `begin` op'unda aktif `model` gönderilsin; assistant başlığı `━━ Assistant · <model> · HH:MM ━━` görünsün (`chat.lua` `opts.model`'i zaten destekliyor).
- [ ] `nvim_bridge.rs`: `/settings <key> <val>` argümanları kalıcı olarak yazılsın (şu an argümanlar yok sayılıp yalnızca panel yenileniyor); Volt Dashboard Settings onay kutuları kalıcı olsun.
- [ ] Canlı etkileşimli doğrulama: `<Space>h` (`sessions/*`), `/compact`, `/subagent` ve native `session/load`.

## Admin Web Paneli & RMM

- [ ] Envanter tablosu görünümü (backend `GET /api/inventory` hazır).
- [ ] `GET /api/usage` toplam görünümü ve token bazlı hız sınırı.
- [ ] Tarayıcı bildirimi (webhook tarafı hazır).
- [ ] Step-up auth için TOTP 2FA.
- [ ] OIDC / SSO: gerçek bir IdP ile canlı doğrulama.

## Backend / Subagent

- [ ] Gerçek backend'lerle canlı doğrulama:
  - `native_compact` (`claude-agent-acp`)
  - süreç başına çoklu oturum
  - `session/fork` primer (cache isabeti de ölçülecek)
  - boşta uzak slot bırakma / lazy acquire (`connect`)
- [ ] `/role` komutu settings tarafında `opencode` backend'ini de desteklesin (`ROLE_BACKENDS` şu an yalnızca `agy`, `claude`).
- [ ] `subagent_broker`: `broker/progress` akışı ve Windows desteği.
