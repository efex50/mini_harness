//! Media (image/audio/video/pdf) capability classification per backend/model,
//! intersected with the ACP agent's advertised `promptCapabilities`.

use crate::config::BackendPreset;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MediaCapabilities {
    pub image: bool,
    pub audio: bool,
    pub video: bool,
    pub pdf: bool,
}

fn cap_bool(caps: &serde_json::Value, key: &str) -> bool {
    caps.get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

const GEMINI: MediaCapabilities = MediaCapabilities {
    image: true,
    audio: true,
    video: true,
    pdf: true,
};
const IMAGE_PDF: MediaCapabilities = MediaCapabilities {
    image: true,
    audio: false,
    video: false,
    pdf: true,
};
const IMAGE_ONLY: MediaCapabilities = MediaCapabilities {
    image: true,
    audio: false,
    video: false,
    pdf: false,
};

impl MediaCapabilities {
    /// Classify by model name (and backend as fallback when no model given).
    pub fn for_model(backend: BackendPreset, model: Option<&str>) -> Self {
        let m = model
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let Some(m) = m else {
            return match backend {
                BackendPreset::Gemini | BackendPreset::Agy => GEMINI,
                BackendPreset::Claude | BackendPreset::ClaudeAdapter => IMAGE_PDF,
                _ => Self::default(),
            };
        };
        // Strip a provider prefix such as `google/gemini-2.5-pro`.
        let name = m.rsplit('/').next().unwrap_or(&m);

        if name.starts_with("deepseek") || name == "big-pickle" {
            return Self::default();
        }
        if name.starts_with("gemini") {
            return GEMINI;
        }
        if name.starts_with("claude")
            || name.contains("opus")
            || name.contains("sonnet")
            || name.contains("haiku")
        {
            return IMAGE_PDF;
        }
        if ["gpt-4o", "gpt-5", "o3", "o4"]
            .iter()
            .any(|p| name.starts_with(p))
        {
            return IMAGE_PDF;
        }
        if name.contains("-vl") || name.contains("vision") {
            return IMAGE_ONLY;
        }
        Self::default()
    }

    /// Intersect with ACP `promptCapabilities` advertised by the agent.
    pub fn intersect_acp(self, acp_prompt_caps: &serde_json::Value) -> Self {
        Self {
            image: self.image && cap_bool(acp_prompt_caps, "image"),
            audio: self.audio && cap_bool(acp_prompt_caps, "audio"),
            video: self.video
                && (cap_bool(acp_prompt_caps, "video")
                    || cap_bool(acp_prompt_caps, "embeddedContext")),
            pdf: self.pdf && cap_bool(acp_prompt_caps, "embeddedContext"),
        }
    }

    pub fn for_agent(
        backend: BackendPreset,
        model: Option<&str>,
        acp_prompt_caps: &serde_json::Value,
    ) -> Self {
        Self::for_model(backend, model).intersect_acp(acp_prompt_caps)
    }

    pub fn supports_mime(self, mime: &str) -> bool {
        let m = mime.trim().to_ascii_lowercase();
        if m == "application/pdf" {
            self.pdf
        } else if m.starts_with("image/") {
            self.image
        } else if m.starts_with("audio/") {
            self.audio
        } else if m.starts_with("video/") {
            self.video
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gemini_and_agy_default() {
        assert_eq!(
            MediaCapabilities::for_model(BackendPreset::Gemini, None),
            GEMINI
        );
        assert_eq!(
            MediaCapabilities::for_model(BackendPreset::Agy, None),
            GEMINI
        );
        assert_eq!(
            MediaCapabilities::for_model(BackendPreset::Agy, Some("gemini-2.5-pro")),
            GEMINI
        );
    }

    #[test]
    fn claude_models() {
        for (b, m) in [
            (BackendPreset::Claude, Some("sonnet")),
            (BackendPreset::ClaudeAdapter, Some("claude-opus-4")),
            (BackendPreset::Agy, Some("claude-sonnet-4")),
            (BackendPreset::OpenCode, Some("anthropic/haiku-4")),
            (BackendPreset::Claude, None),
        ] {
            assert_eq!(MediaCapabilities::for_model(b, m), IMAGE_PDF, "{b:?} {m:?}");
        }
    }

    #[test]
    fn openai_models() {
        for m in ["gpt-4o-mini", "gpt-5", "o3-mini", "o4"] {
            assert_eq!(
                MediaCapabilities::for_model(BackendPreset::OpenCode, Some(m)),
                IMAGE_PDF,
                "{m}"
            );
        }
    }

    #[test]
    fn vl_models() {
        assert_eq!(
            MediaCapabilities::for_model(BackendPreset::OpenCode, Some("qwen2.5-vl-72b")),
            IMAGE_ONLY
        );
        assert_eq!(
            MediaCapabilities::for_model(BackendPreset::OpenCode, Some("some-vision-x")),
            IMAGE_ONLY
        );
    }

    #[test]
    fn text_only_models() {
        for m in [
            "deepseek-chat",
            "deepseek/deepseek-reasoner",
            "big-pickle",
            "llama3",
        ] {
            assert_eq!(
                MediaCapabilities::for_model(BackendPreset::OpenCode, Some(m)),
                MediaCapabilities::default(),
                "{m}"
            );
        }
        assert_eq!(
            MediaCapabilities::for_model(BackendPreset::OpenCode, None),
            MediaCapabilities::default()
        );
    }

    #[test]
    fn acp_intersection() {
        let caps = json!({"image": true, "audio": false, "embeddedContext": true});
        let g = MediaCapabilities::for_agent(BackendPreset::Agy, None, &caps);
        assert_eq!(
            g,
            MediaCapabilities {
                image: true,
                audio: false,
                video: true,
                pdf: true
            }
        );
        let none = MediaCapabilities::for_agent(BackendPreset::Agy, None, &json!({}));
        assert_eq!(none, MediaCapabilities::default());
        let c = MediaCapabilities::for_agent(
            BackendPreset::Claude,
            Some("sonnet"),
            &json!({"image": true, "audio": true}),
        );
        assert!(c.image && !c.pdf && !c.audio && !c.video);
    }

    #[test]
    fn mime_support() {
        let c = GEMINI;
        assert!(c.supports_mime("image/png"));
        assert!(c.supports_mime("audio/ogg"));
        assert!(c.supports_mime("video/mp4"));
        assert!(c.supports_mime("application/pdf"));
        assert!(!c.supports_mime("text/plain"));
        let t = MediaCapabilities::default();
        assert!(!t.supports_mime("image/png"));
        assert!(!IMAGE_PDF.supports_mime("audio/ogg"));
    }
}
