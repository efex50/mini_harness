# Kişisel Manager: `fast` / `coder` Subagent'ları ve Kullanıcıya Özel Ajan Sınırı

- **Durum:** açık (kişisel manager'ın ilk sürümünden sonraki sürüm)
- **Tarih:** 2026-12-22

## Bağlam

Admin olmayan Telegram kullanıcıları Main Agent yerine `mini_harness/users/<id>/` içinde, yalnızca kendi klasörünü gören (`confined`) kişisel bir manager'la konuşur. İlk sürümde `subagent` aracı kapalıdır, çünkü alt ajanlar bu kısıtlamanın dışında kalabiliyor.

Kullanıcı isteği (2026-12-22): kişisel manager `fast` ve `coder` rollerini subagent olarak çağırabilsin. Ajan sınırı 6 olsun; koda gömülü olmasın, kullanıcı başına tutulsun ve Admin ayarlasın.

## Yapılacaklar / Doğrulama

- [ ] Alt ajanlar üst görevin `confined` modunu devralır: aynı klasör, katı bwrap, `allow_outside`/git/podman kapalı. Devralınamıyorsa başlatma reddedilir (fail-closed).
- [ ] Yalnızca `fast` ve `coder` rolleri açılır; diğer roller ve elle backend/model seçimi reddedilir.
- [ ] Rol adaylarından yalnızca yerleşik dosya/shell araçları kapatılabilen veya bwrap'e alınan backend'ler seçilir (bugün sunucu tarafında yalnızca Claude güvenli; Codex için `confine_codex` sunucu başlatma yoluna bağlanmalı).
- [ ] Sınır kullanıcı kaydında kalıcı tutulur; varsayılan 6 bir ayardan gelir.
- [ ] Admin, sınırı Telegram özel sohbetinden kullanıcı başına görür ve değiştirir; değişiklik audit'e yazılır.
- [ ] Sınır sunucu/worker tarafında uygulanır (prompt'ta değil), iç içe çağrılar da sayılır. Dolunca açık bir hata döner.
- [ ] Netleştir: 6, aynı anda çalışan ajan sayısı mı (varsayım: evet) ve manager'ın kendisi sayılıyor mu (varsayım: hayır).
- [ ] Test: alt ajan kardeş kullanıcı klasörünü ve `/home/efe`'yi okuyamaz; sınır iki kullanıcı için bağımsız çalışır.
