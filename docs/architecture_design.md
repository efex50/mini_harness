# `mini_harness` — ACP CLI Harness Mimari Tasarımı

`agy acp` ve `claude acp` (veya `@agentclientprotocol/claude-agent-acp` adaptörü) ile **Agent Client Protocol (ACP v1)** üzerinden konuşan, **tek binary** olarak hem **ACP Client** hem de dahili **MCP stdio tool server** (`ls`, `read`, `edit`, `shell`) rollerini üstlenen hafif Rust CLI harness tasarımı.

---

## 1. Yüksek Seviye Mimari

ACP v1 native olarak yalnızca `fs/read_text_file`, `fs/write_text_file` ve `terminal/*` client callback'lerini tanımlar; `ls` ve hedefli `edit` (search-and-replace) için standart ACP client RPC'si bulunmaz. Hibrit mimari bu boşluğu tek bir ortak `tools` motoruyla kapatır:

```mermaid
flowchart TB
    User["Kullanıcı (REPL / -p one-shot)"] --> CLI["mini_harness CLI (ui + config)"]
    CLI --> ACP["ACP Client (rpc + session lifecycle)"]
    ACP <-->|"JSON-RPC 2.0 (NDJSON / stdio)"| Agent["ACP Agent Process\n(agy acp / claude acp / --cmd)"]
    ACP --> Callbacks["ACP Client Callbacks\nfs/*, terminal/*, request_permission"]
    Agent <-->|"MCP (JSON-RPC 2.0 / stdio)"| MCP["mini_harness mcp-serve\n(session/new mcpServers ile spawn)"]
    Callbacks --> Core["Ortak Tool Motoru + WorkspaceGuard\n(ls, read, edit, shell, TerminalManager)"]
    MCP --> Core
    CLI -->|"REPL slash (/ls, /read, ...)\nveya mini_harness tool"| Core
```

### Temel Tasarım İlkeleri
- **Tek binary, çift rol:** `mini_harness` varsayılan olarak ACP client (REPL veya `-p` tek prompt) çalışır. `session/new` çağrısında `mcpServers` içine kendi binary yolunu (`std::env::current_exe()`) `["mcp-serve", "--root", "<cwd>"]` argümanlarıyla ekler.
- **Tek kaynak tool mantığı:** `ls`, `read`, `edit`, `shell` iş mantığı ve path güvenliği yalnızca `src/tools/` altında yaşar; hem ACP callback'leri hem dahili MCP server hem de doğrudan CLI/REPL slash komutları aynı çekirdeği kullanır.
- **Standart çıktı hijyeni:** ACP ve MCP stdio transport'larında `stdout` kesinlikle yalnızca NDJSON protokol mesajlarına ayrılır; tüm tanılama/hata log'ları `stderr` veya `--log-file` üzerinden akıtılır.

---

## 2. Protokol Akışı (ACP + MCP)

```mermaid
sequenceDiagram
    participant U as Kullanıcı / UI
    participant H as mini_harness (ACP Client)
    participant A as ACP Agent (agy / claude)
    participant M as mini_harness mcp-serve

    H->>A: initialize (protocolVersion: 1, fs + terminal caps)
    A-->>H: agentInfo, agentCapabilities, authMethods
    H->>A: session/new (cwd, mcpServers: [mini_harness mcp-serve])
    A->>M: spawn + MCP initialize / tools/list
    M-->>A: tools: [ls, read, edit, shell]
    A-->>H: sessionId

    U->>H: Prompt metni
    H->>A: session/prompt (sessionId, ContentBlock::Text)
    loop Akış Boyunca
        A-->>H: session/update (agent_message_chunk, thought, tool_call)
        H-->>U: Canlı terminal çıktısı
        opt İzin Gerektiren İşlem
            A->>H: session/request_permission (toolCall, options)
            H->>U: Policy kontrolü / İnteraktif onay
            H-->>A: outcome: selected(optionId)
        end
        opt Native ACP Callback
            A->>H: fs/read_text_file | fs/write_text_file | terminal/*
            H-->>A: Sonuç (WorkspaceGuard + TerminalManager)
        end
        opt MCP Tool Çağrısı
            A->>M: tools/call (ls | read | edit | shell)
            M-->>A: Tool sonucu (metin + isError)
        end
    end
    A-->>H: session/prompt result (stopReason)
```

---

## 3. Proje ve Modül Yapısı

### Bağımlılıklar (`Cargo.toml`)
Hafif, hızlı derlenen 5 temel crate:
- `tokio` (`rt-multi-thread`, `macros`, `io-util`, `io-std`, `process`, `sync`, `time`, `signal`) — async stdio, child process ve timeout yönetimi
- `serde` (`derive`) ve `serde_json` — JSON-RPC 2.0, ACP v1 ve MCP şema serileştirme
- `clap` (`derive`) — CLI argüman ve alt komut ayrıştırma
- `anyhow` — bağlamsal hata yönetimi

### Dosya Ağacı (`src/`)
| Dosya | Sorumluluk |
|---|---|
| `src/main.rs` | `clap` CLI tanımı, `run` (varsayılan REPL/`-p`), `mcp-serve`, `tool` alt komut yönlendirmesi |
| `src/config.rs` | Backend preset'leri (`agy`, `claude`, `claude-adapter`, `--cmd`), permission policy, workspace root ayarları |
| `src/rpc.rs` | Çift yönlü JSON-RPC 2.0 NDJSON transport: eşzamanlı outgoing request (`id -> oneshot`), incoming request dispatcher ve notification kanalı |
| `src/acp/mod.rs` | `AcpClient` yaşam döngüsü: process spawn (`kill_on_drop`), `initialize`, `session/new`, `session/prompt`, `session/cancel` |
| `src/acp/types.rs` | ACP v1 wire struct'ları (`InitializeParams`, `ClientCapabilities`, `NewSessionParams`, `McpServerStdio`, `PromptParams`, `SessionUpdate`, `RequestPermissionParams`, `Fs*`, `Terminal*`) |
| `src/acp/callbacks.rs` | Agent→Client callback handler'ları: `fs/read_text_file`, `fs/write_text_file`, `terminal/create\|output\|wait_for_exit\|kill\|release`, `session/request_permission` |
| `src/tools/mod.rs` | `WorkspaceGuard` (canonical path doğrulama, root dışına çıkma engeli) ve ortak `ToolOutput` tipi |
| `src/tools/ls.rs` | `ls` tool implementasyonu |
| `src/tools/read.rs` | `read` tool implementasyonu |
| `src/tools/edit.rs` | `edit` tool implementasyonu |
| `src/tools/shell.rs` | `shell` tool implementasyonu + ACP `terminal/*` için `TerminalManager` |
| `src/mcp.rs` | `mini_harness mcp-serve`: MCP stdio JSON-RPC sunucusu (`initialize`, `notifications/initialized`, `tools/list`, `tools/call`) |
| `src/ui.rs` | İnteraktif REPL, tek seferlik (`-p`) akış, streaming renderer, izin istemi, Ctrl+C ile `session/cancel` |

---

## 4. Backend Preset'leri (`agy` ve `claude`)

CLI, standart preset'ler ve özel komut override'ı ile her iki ekosistemi sorunsuz destekler:

| `--backend` Değeri | Çalıştırılan Komut | Notlar |
|---|---|---|
| `agy` *(varsayılan)* | `agy acp --stdio` | Native ACP v1 sunucusu; `--permission auto-all` seçiliyse isteğe bağlı `--dangerously-skip-permissions` eklenebilir veya izinler client tarafında onaylanabilir. |
| `claude` | `claude acp` *(veya `CLAUDE_ACP_CMD` env)* | Yerel `claude` CLI native ACP destekliyorsa doğrudan bağlanır; komut desteklenmiyorsa hızlı hata mesajıyla `claude-adapter` / `--cmd` yönlendirmesi yapar. |
| `claude-adapter` | `claude-agent-acp` (PATH'te varsa) yoksa `npx -y @agentclientprotocol/claude-agent-acp` | Resmi topluluk ACP↔Claude Code adaptörü. |
| `--cmd "<komut ...>"` | Kullanıcının verdiği herhangi bir ACP stdio komutu | Özel flag'ler veya üçüncü parti ACP ajanları (`opencode acp`, mock test ajanı vb.) için. |

> [!NOTE]
> `session/new` çağrısında `mcpServers` enjeksiyonu `--no-mcp` bayrağıyla kapatılabilir; böylece yalnızca ajanın kendi yerleşik araçları + ACP native callback'leriyle test yapmak da mümkündür.

---

## 5. Temel Tool Spesifikasyonları

Tüm 4 tool `WorkspaceGuard` üzerinden geçer (varsayılan olarak `--cwd` dışındaki path'ler reddedilir; gerekirse `--allow-outside-workspace` ile gevşetilebilir).

| Tool | Parametreler | Davranış ve Çıktı | ACP Native Eşleşmesi |
|---|---|---|---|
| **`ls`** | `path?: string` (varsayılan `.`), `depth?: number` (varsayılan `1`, maks `4`), `show_hidden?: bool` (varsayılan `false`), `max_entries?: number` (varsayılan `200`) | Dizinleri önce, sonra dosyaları alfabetik sıralar; tür (`d`/`f`/`l`), boyut ve göreli yol döner. `max_entries` aşılırsa kırpma bilgisi ekler. | *(ACP native karşılığı yok — MCP üzerinden sağlanır)* |
| **`read`** | `path: string`, `offset?: number` (1-tabanlı satır, varsayılan `1`), `limit?: number` (varsayılan `200`, maks `2000`) | Binary dosya (NUL byte) tespiti yapar; satır numaralı (`123 \| ...`) içerik, toplam satır sayısı ve kırpma özeti döner (64 KiB çıktı limiti). | `fs/read_text_file` (`path`, `line`, `limit`) aynı çekirdeği çağırır |
| **`edit`** | `path: string`, `old_text: string`, `new_text: string`, `replace_all?: bool` (varsayılan `false`), `create_if_missing?: bool` (varsayılan `false`) | `old_text` boş ve `create_if_missing: true` ise yeni dosya oluşturur. Aksi halde `old_text`'i arar; `replace_all: false` iken `0` veya `>1` eşleşmede güvenli hata döner. Atomik yazma (temp file + rename) yapar ve kısa değişim özeti üretir. | `fs/write_text_file` (`path`, `content`) tam dosya yazma için aynı atomik yazıcıyı kullanır |
| **`shell`** | `command: string`, `cwd?: string`, `timeout_ms?: number` (varsayılan `30_000`, maks `300_000`) | `sh -c <command>` çalıştırır; stdout/stderr'i yakalar (64 KiB limit), timeout aşımında alt süreci sonlandırır, exit code + süre + çıktı döner. | `terminal/create`, `terminal/output`, `terminal/wait_for_exit`, `terminal/kill`, `terminal/release` ortak `TerminalManager` üzerinde çalışır |

---

## 6. CLI Kullanımı ve İzin Politikası

### Komut Örnekleri
```bash
# İnteraktif REPL (varsayılan: agy)
mini_harness --backend agy --cwd /path/to/repo

# Claude ACP ile tek seferlik prompt (-p)
mini_harness --backend claude -p "Cargo.toml dosyasını oku ve bağımlılıkları özetle"

# Claude adapter ile otomatik onaylı çalışma
mini_harness --backend claude-adapter --permission auto-all -p "testleri çalıştır"

# Özel ACP komutu
mini_harness --cmd "agy acp --stdio --sandbox" --show-thoughts

# Tool'ları ajansız doğrudan test etme
mini_harness tool ls . --depth 2
mini_harness tool read Cargo.toml --offset 1 --limit 20
```

### REPL Slash Komutları
- `/ls [path]`, `/read <path> [offset] [limit]`, `/edit ...`, `/shell <cmd>` — tool motorunu doğrudan çalıştırır
- `/mode <ask|auto-read|auto-all>` — izin politikasını oturum içinde değiştirir
- `/status` — aktif backend, `sessionId`, workspace root ve izin modunu gösterir
- `/exit` veya `Ctrl+D` — oturumu temiz şekilde kapatır (`Ctrl+C` aktif turda `session/cancel` gönderir)

### İzin Politikaları (`--permission`)
1. **`auto-read` *(varsayılan)*:** `ls` ve `read` / `fs/read_text_file` otomatik onaylanır; `edit`, `fs/write_text_file`, `shell`, `terminal/create` ve bilinmeyen tool'lar kullanıcıdan onay ister.
2. **`ask`:** Tüm `session/request_permission` çağrıları interaktif sorulur (`-p` non-interactive modda reddedilir veya uyarı verir).
3. **`auto-all`:** Tüm izin istekleri `allow_once` / `allow_always` seçeneğiyle otomatik onaylanır.

> [!IMPORTANT]
> **MCP vs. ACP İzin Sınırı:** ACP ajanları (`agy`, `claude`) bir MCP tool'unu çalıştırmadan önce genellikle kendi permission katmanı üzerinden client'a `session/request_permission` gönderir. Ek olarak `mcp-serve` tarafında da `WorkspaceGuard` her zaman aktiftir; yani ajan izin sormadan MCP çağırsa bile workspace dışına dosya okuma/yazma yapılamaz.

---

## 7. Doğrulama ve Test Planı

Implementasyon tamamlandığında şu katmanlarla doğrulama yapılacaktır:
1. **Birim testleri (`cargo test`):**
   - `WorkspaceGuard`: normal yollar, `../` path traversal reddi, symlink kaçış reddi
   - `ls`, `read`, `edit`, `shell`: satır aralığı, tekil/çoklu eşleşme hataları, yeni dosya oluşturma, timeout kill ve çıktı kırpma
   - `rpc.rs`: eşzamanlı request/response eşleştirme, ters yönlü callback ve notification yönlendirme
   - `mcp.rs`: `initialize` → `tools/list` → `tools/call` (4 tool) protokol doğrulaması
2. **Entegrasyon testi (Mock ACP Agent):**
   - Test içinde sahte bir ACP stdio süreci çalıştırılarak `initialize` → `session/new` → `session/prompt` → `fs/read_text_file` + `fs/write_text_file` + `terminal/*` + `session/request_permission` + `session/update` streaming akışının uçtan uca doğrulanması
3. **Canlı Smoke Test:**
   - `agy acp --stdio` ile gerçek ACP el sıkışması (`initialize`) ve `cargo build` / `cargo clippy` kontrolleri

---

## 8. Implementasyon Sırası (Onay Sonrası)
1. `Cargo.toml` bağımlılıklarını ekle ve proje iskeletini (`config.rs`, `main.rs`) kur.
2. `src/tools/` (`WorkspaceGuard`, `ls`, `read`, `edit`, `shell`, `TerminalManager`) + birim testlerini yaz.
3. `src/rpc.rs` (çift yönlü JSON-RPC 2.0 NDJSON transport) + `src/mcp.rs` (dahili MCP stdio server) katmanlarını yaz.
4. `src/acp/` (`types.rs`, `callbacks.rs`, `mod.rs`) ile ACP v1 istemcisini ve `agy`/`claude` backend preset'lerini yaz.
5. `src/ui.rs` ile REPL + `-p` one-shot arayüzünü, izin istemini ve `Ctrl+C` iptalini bağla.
6. Mock ACP entegrasyon testlerini ve `agy acp` smoke testini çalıştırıp tüm hataları temizle.
