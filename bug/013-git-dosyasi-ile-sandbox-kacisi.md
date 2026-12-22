# 013 — Çalışma alanındaki `.git` dosyası shell sandbox'ına keyfi dizin bağlatabiliyor

- **Tarih:** 2026-12-22
- **Önem:** yüksek
- **Bileşen:** `crates/harness-core/src/tools/shell.rs` (`resolve_worktree_git_dirs`, `worktree_git_bind_args`)

## Belirti

Çalışma alanında `.git` bir dosyaysa `gitdir: <yol>` satırındaki yol (ve `commondir`) denetlenmeden bwrap içine **yazılabilir** bağlanıyor. Ajan `gitdir: /home/efe` yazarsa bir sonraki shell bütün ev dizinini okuyup yazabilir. Koddan doğrulandı, çalıştırılarak denenmedi.

Benzer: `.mini_harness/skills` sembolik linkse hedefi salt okunur bağlanıyor.

## Durum

Kişisel kullanıcı klasörlerinde (`confined`) kapalı ve testli. Normal projelerde ve Main Agent shell'inde **açık**.

## Olası çözüm

Hedefi yalnızca gerçek bir worktree ise bağla: `<ana depo>/.git/worktrees/<ad>` biçimi, geri işaret eden `gitdir` dosyası bu çalışma alanını göstermeli ve ana depo worker'ın izinli kökünde olmalı.

## Doğrulama

`gitdir: /home/efe` içeren `.git` ile shell'den `ls /home/efe` başarısız olmalı; gerçek worktree'de `git status` çalışmaya devam etmeli.
