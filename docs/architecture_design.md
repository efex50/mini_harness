# `mini_harness` — Mimari Tasarım Özeti

> Güncelleme: 2026-12-14. Bu belge üst düzey tasarımı ve gerekçeleri özetler. Ayrıntılar için [`../architecture.md`](../architecture.md) ve aşağıdaki crate belgelerine bakın.

`mini_harness`, **Agent Client Protocol (ACP v1)** üzerinden AI ajanlarıyla (`agy`/Gemini, Claude, OpenCode, özel komut) konuşan ve onlara **MCP stdio** üzerinden ortak tool'lar sunan bir Rust harness'ıdır. Aynı kod tabanı bir **Fleet/RMM** sistemi (merkezi sunucu, worker daemon'ları, bearer kimlik doğrulamalı Admin HTTP/SSE API) içerir.

---

## 1. Workspace Yapısı

Cargo workspace: kök `mini_harness` facade paketi (birleşik CLI + `mini_harness::*` re-export'ları + uçtan uca testler) ve 8 crate.

| Crate | Tür | Sorumluluk | Belge |
|---|---|---|---|
| `harness-core` | lib | NDJSON JSON-RPC, TLS, kimlik, politika, `.cast`, `WorkspaceGuard` ve temel dosya/shell tool'ları | [ARCHITECTURE.md](../crates/harness-core/ARCHITECTURE.md) |
| `harness-diag` | lib | `tracing` tanılaması: redaksiyonlu ring buffer, log sorguları, panic hook, stdio guard | [ARCHITECTURE.md](../crates/harness-diag/ARCHITECTURE.md) |
| `repl-core` | lib | Sans-IO REPL çekirdeği: reducer, slash komutları, onay kuyruğu, oturum kilidi, kayıt | [ARCHITECTURE.md](../crates/repl-core/ARCHITECTURE.md) |
| `harness-agent` | lib | ACP istemcisi, backend'ler, MCP, subagent/roller, ayarlar, geçmiş | [ARCHITECTURE.md](../crates/harness-agent/ARCHITECTURE.md) |
| `worker` | lib + bin | Tam worker daemon (ACP ve PTY opsiyonel feature) | [ARCHITECTURE.md](../crates/worker/ARCHITECTURE.md) |
| `worker-lite` | bin | ACP ve PTY içermeyen hafif worker | [ARCHITECTURE.md](../crates/worker-lite/ARCHITECTURE.md) |
| `server` | lib + bin | Fleet hub, uzak ACP köprüsü, bearer kimlik doğrulamalı Admin HTTP/SSE | [ARCHITECTURE.md](../crates/server/ARCHITECTURE.md) |
| `client` | lib + bin | Neovim UI/bridge, terminal REPL, one-shot, fleet CLI | [ARCHITECTURE.md](../crates/client/ARCHITECTURE.md) |

Bağımlılık kuralları:

- `harness-core` hiçbir workspace crate'ine bağlı değildir.
- `tracing-subscriber` yalnızca `harness-diag`'ın normal bağımlılığıdır; diğer crate'ler `tracing` facade'ını kullanır.
- `repl-core` terminal I/O yapmaz (`crossterm` yok).
- `server`, `client` ve `worker` birbirine bağlı değildir; ağ protokolüyle konuşurlar.

---

## 2. ACP + MCP Hibrit Modeli

ACP v1 yalnızca `fs/read_text_file`, `fs/write_text_file`, `terminal/*` ve izin callback'lerini tanımlar; `ls`, hedefli `edit` ve `search` için karşılık yoktur. Bu boşluk ortak tool motorunun hem ACP callback'lerine hem MCP'ye açılmasıyla kapatılır.

```mermaid
flowchart TB
    NV["Neovim UI"] <-->|NDJSON / stdio| Bridge["nvim-bridge (repl-core)"]
    Term["Terminal REPL / -p"] --> Session
    Bridge --> Session["AcpSession (harness-agent)"]
    Session <-->|"ACP JSON-RPC (stdio)"| Agent["Ajan süreci (agy / claude / opencode / custom)"]
    Session --> CB["ACP callback'leri: fs, terminal, permission"]
    Agent <-->|MCP stdio| MCP["mini_harness mcp-proxy / mcp-serve"]
    CB --> Tools["Tool motoru + WorkspaceGuard"]
    MCP --> Tools
```

- Tool'lar: `ls`, `read`, `edit`, `shell`, `search`, `subagent`, `fleet`. İlk beşi `harness-core`, son ikisi `harness-agent` içindedir.
- ACP ve MCP transport'larında `stdout` yalnızca protokol mesajlarına ayrılır.
- İzin modları: `auto-read`, `plan`, `ask`, `auto-all`.
- Dosya erişimi `WorkspaceGuard` ile sınırlıdır; sandbox'lı shell `bwrap` kullanır.

---

## 3. İstemci Arayüzleri

| Arayüz | Giriş | Yapı |
|---|---|---|
| **Neovim Native Buffer UI** (v2) | `mini_harness ui` | İzole Neovim (`--clean`, `NVIM_APPNAME=mini-harness`), gömülü Lua; durum Rust tarafında `nvim-bridge` + `repl-core` |
| **Terminal REPL** | `mini_harness` / `-p` | `crates/client/src/repl.rs`; Neovim olmayan ortamlar, SSH ve otomasyon için. Henüz `repl-core` üzerinde çalışmaz |

Tasarım ve uygulama durumu: [`nvim_repl_ui_plan.md`](archive/nvim_repl_ui_plan.md). `ratatui` TUI kaldırılmıştır.

---

## 4. Fleet / RMM

```mermaid
flowchart LR
    Ctl["fleet CLI (ctl)"] --> Server
    Admin["Neovim ve betikler (Admin HTTP/SSE)"] --> Server["server (fleet hub)"]
    W["worker"] -->|dışa bağlantı| Server
    WL["worker-lite"] -->|dışa bağlantı| Server
```

- Worker'lar her zaman hub'a dışarıdan bağlanır; sunucu worker'a bağlantı açmaz.
- `worker`: exec, dosya, sağlık, envanter, tünel; ayrıca ACP prompt görevleri ve PTY shell.
- `worker-lite`: düşük RAM'li makineler için aynı daemon'un ACP ve PTY'siz derlemesi.
- `connect`: yerel istemciden sunucudaki ACP ajanına uzak köprü.

---

## 5. Güvenlik İlkeleri

Hedef, kullanılabilir varsayılanlar ve değişmeyen bir taban güvenliktir; sıkılık profillerle (`dev` / `lan` / `internet`) ayarlanır ve hata mesajları çözümü söyler.

Taban kurallar:

- Sırlar hash'li saklanır ve log'a yazılmaz.
- Admin HTTP dinleyicisi varsayılan olarak loopback’e bağlanır. API, bearer kimlik doğrulaması, RBAC ve grup kapsamı uygular.
- Admin Agent’ın `admin_tokens` aracı token oluşturma veya döndürme işlemi sunmaz. Onaylı tek makinelik provisioning isteğinin aktivasyon sırrını bir Admin bearer istemcisi teslim alır.
- Audit log açıktır.

Sınır bazında mekanizmalar için [`../architecture.md`](../architecture.md) belgesine bakın.
