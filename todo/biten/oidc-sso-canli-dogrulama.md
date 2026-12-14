> Historical: the Web UI was removed on 2026-12-14 (see branch `web`).

# OIDC / SSO Canlı Doğrulama (iptal: özellik kaldırıldı)

- **Durum:** tamamlandı — iptal edildi (özellik kaldırıldı)
- **Tarih:** 2026-12-14

## Bağlam

OIDC / SSO yalnızca tarayıcı tabanlı Vue Web UI için vardı. Web UI kaldırıldığında (`web/` silindi, kaynak git dalı `web` üzerinde duruyor) `/auth/oidc/*`, state çerezleri, PKCE, discovery, code exchange ve `oidc.json` yüklemesi de kaldırıldı. Gerçek bir dış IdP ile canlı doğrulama artık geçerli değil.

Admin HTTP API yalnızca bearer token kabul eder. `DeviceOwnerStore` (`device_owners.json`) OIDC'den ayrıldı ve cihaz sahipliği için korunuyor. `serve.toml` içindeki `[oidc]` tablosu açık bir kaldırılma hatasıyla reddedilir; eski `oidc.json` dosyaları artık yüklenmez ve operatör tarafından arşivlenebilir veya silinebilir.

## Yapılacaklar / Doğrulama

- [x] Canlı OIDC / SSO doğrulaması iptal edildi; özellik kaldırıldı.
