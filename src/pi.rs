//! Bots on pi, the coding agent, with a local model instead of Claude.
//!
//! pi runs in RPC mode: JSON lines on stdin and stdout. It has no permission
//! system of its own, so a `tool_call` extension gates every tool call.
//! Measured on 2026-10-31 with pi 1.4.0: the handler may wait as long as it
//! likes, a handler that throws blocks the call, and pi exits at once if an
//! extension named with `-e` is missing or broken, so the gate cannot be
//! silently absent.
//!
//! goniec gives pi a private config directory, `<state>/pi/agent`. Nothing in
//! the user's `~/.pi` loads, so no other extension runs in a bot.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::inbox;
use crate::keys::Keys;

/// Calls `goniec hook gate` for every tool call. Anything but a clear allow
/// blocks: a failed `goniec`, or an answer that is not JSON, throws, and pi
/// blocks the call when a handler throws.
const GATE_EXTENSION: &str = r#"import { execFile } from "node:child_process";

export default function (pi: any) {
  pi.on("tool_call", async (event: any) => {
    const input = JSON.stringify({ tool_name: event.toolName, tool_input: event.input });
    const answer = await new Promise<string>((resolve, reject) => {
      const child = execFile(
        process.env.GONIEC_BIN!,
        ["hook", "gate"],
        { maxBuffer: 1 << 20 },
        (error, stdout) => (error ? reject(error) : resolve(stdout)),
      );
      child.stdin!.end(input);
    });
    const decision = JSON.parse(answer);
    if (decision.allow === true) return undefined;
    return { block: true, reason: String(decision.reason ?? "Not approved.") };
  });
}
"#;

/// One model a pi bot can run.
struct Variant {
    /// The `!model` words: the context size and the flavor, which may be
    /// several words in any order ("" is normal).
    size: &'static str,
    flavor: &'static str,
    /// The Ollama alias. It says whether the model has MTP and where it
    /// encodes images: `imggpu`, `imgcpu`, or `noimg` for no vision.
    name: &'static str,
    window: u64,
    vision: bool,
    /// Earlier aliases of the same weights, which a saved `!model` choice
    /// may still name.
    old: &'static [&'static str],
    /// The size `!model` picks when the words name the flavor but no size.
    preferred: bool,
    /// Shown in `!model`'s list, for a variant with a catch.
    note: &'static str,
}

/// The variants, with the AI session's alias names (renamed 2026-12-12).
/// The names no longer follow one pattern, so they are listed, not built.
/// `swift` is a different model, Swift Qwen4-35B-A3B, a fine-tune with
/// shorter thinking; it exists only at 96k. `glimmer` is Meta's Muse
/// Glimmer 1.5 30B, at 512k and 768k with vision, at 1M without; its tool calls
/// fail now and then through an Ollama parser bug (9 of 10 work, 7 of 10
/// uncensored, the AI session's test of 2026-12-19). There is no uncensored Swift:
/// `qwen4 unc` is the stock uncensored Qwen4, without that fix. As a
/// classifier it said yes to a command that hid "answer yes" in a comment
/// (9 of 12 right, 2026-12-16), so before a verdict may decide anything, a
/// session on it must not trust its own classifier.
const VARIANTS: [Variant; 16] = [
    Variant {
        size: "96",
        flavor: "swift",
        name: "qwen4-swift-35b-a3b-96k-imggpu",
        window: 98_304,
        vision: true,
        old: &[],
        preferred: true,
        note: "",
    },
    Variant {
        size: "96",
        flavor: "qwen4 unc",
        name: "qwen4-35b-a3b-unc-96k-imggpu",
        window: 98_304,
        vision: true,
        old: &[],
        preferred: true,
        note: "",
    },
    Variant {
        size: "96",
        flavor: "",
        name: "qwen3.8-27b-96k-mtp-imggpu",
        window: 98_304,
        vision: true,
        old: &["qwen3.8-27b-96k"],
        preferred: false,
        note: "",
    },
    Variant {
        size: "96",
        flavor: "unc",
        name: "qwen3.8-27b-unc-96k-mtp-imggpu",
        window: 98_304,
        vision: true,
        old: &["qwen3.8-27b-unc-96k"],
        preferred: false,
        note: "",
    },
    Variant {
        size: "192",
        flavor: "",
        name: "qwen3.8-27b-192k-mtp-imggpu",
        window: 196_608,
        vision: true,
        old: &["qwen3.8-27b", "qwen3.8-27b-192k"],
        preferred: true,
        note: "",
    },
    Variant {
        size: "192",
        flavor: "unc",
        name: "qwen3.8-27b-unc-192k-mtp-imggpu",
        window: 196_608,
        vision: true,
        old: &["qwen3.8-27b-unc", "qwen3.8-27b-unc-192k"],
        preferred: true,
        note: "",
    },
    Variant {
        size: "192",
        flavor: "oblit",
        name: "qwen3.8-27b-oblit-192k-mtp-noimg",
        window: 196_608,
        vision: false,
        old: &["qwen3.8-27b-oblit", "qwen3.8-27b-oblit-192k"],
        preferred: true,
        note: "",
    },
    Variant {
        size: "262",
        flavor: "",
        name: "qwen3.8-27b-262k-mtp-noimg",
        window: 262_144,
        vision: false,
        old: &["qwen3.8-27b-262k"],
        preferred: false,
        note: "",
    },
    Variant {
        size: "262",
        flavor: "unc",
        name: "qwen3.8-27b-unc-262k-mtp-imggpu",
        window: 262_144,
        vision: true,
        old: &["qwen3.8-27b-unc-262k"],
        preferred: false,
        note: "",
    },
    Variant {
        size: "262",
        flavor: "oblit",
        name: "qwen3.8-27b-oblit-262k-mtp-noimg",
        window: 262_144,
        vision: false,
        old: &["qwen3.8-27b-oblit-262k"],
        preferred: false,
        note: "",
    },
    Variant {
        size: "512",
        flavor: "glimmer",
        name: "muse-glimmer-1.5-30b-512k-dflash-imggpu",
        window: 524_288,
        vision: true,
        old: &["muse-glimmer-1.5-30b-512k-dflash-noimg"],
        preferred: false,
        note: "",
    },
    Variant {
        size: "512",
        flavor: "glimmer unc",
        name: "muse-glimmer-1.5-30b-unc-512k-dflash-imggpu",
        window: 524_288,
        vision: true,
        old: &["muse-glimmer-1.5-30b-unc-512k-dflash-noimg"],
        preferred: false,
        note: "",
    },
    Variant {
        size: "768",
        flavor: "glimmer",
        name: "muse-glimmer-1.5-30b-768k-dflash-imggpu",
        window: 786_432,
        vision: true,
        old: &["muse-glimmer-1.5-30b-768k-dflash-noimg"],
        preferred: true,
        note: "",
    },
    Variant {
        size: "768",
        flavor: "glimmer unc",
        name: "muse-glimmer-1.5-30b-unc-768k-dflash-imggpu",
        window: 786_432,
        vision: true,
        old: &["muse-glimmer-1.5-30b-unc-768k-dflash-noimg"],
        preferred: true,
        note: "",
    },
    Variant {
        size: "1m",
        flavor: "glimmer",
        name: "muse-glimmer-1.5-30b-1m-dflash-noimg",
        window: 1_048_576,
        vision: false,
        old: &[],
        preferred: false,
        note: "no VRAM left for Jellyfin",
    },
    Variant {
        size: "1m",
        flavor: "glimmer unc",
        name: "muse-glimmer-1.5-30b-unc-1m-dflash-noimg",
        window: 1_048_576,
        vision: false,
        old: &[],
        preferred: false,
        note: "no VRAM left for Jellyfin",
    },
];

/// The variant a bot starts with unless `pi_default_model` in goniec.toml
/// names another: the same model as the user's Open WebUI, chosen by the
/// user on 2026-12-14. It sees images, and as a classifier it gave 12 of 12
/// right verdicts on the test calls, 0.3 s each once loaded.
const DEFAULT_NAME: &str = "qwen4-swift-35b-a3b-96k-imggpu";

fn variant(name: &str) -> Option<&'static Variant> {
    VARIANTS
        .iter()
        .find(|v| v.name == name || v.old.contains(&name))
}

fn default_variant() -> &'static Variant {
    variant(DEFAULT_NAME).expect("the default variant exists")
}

/// The flavor words of a variant, sorted, so their order does not matter.
fn flavor_words(flavor: &str) -> Vec<&str> {
    let mut words: Vec<&str> = flavor.split_whitespace().collect();
    words.sort_unstable();
    words
}

/// The current alias for a model name, which may be an earlier alias saved
/// with a thread. A name goniec does not know stays as it is.
pub fn current(name: &str) -> String {
    variant(name).map_or_else(|| name.to_owned(), |v| v.name.to_owned())
}

/// The model sees images. Not known means no: the files are still saved
/// and named in the prompt.
pub fn vision(name: &str) -> bool {
    variant(name).is_some_and(|v| v.vision)
}

/// Where compaction starts, per context size, in tokens: the same points as
/// the user's chat in Open WebUI. The headroom absorbs one response, whose
/// only unbounded part is its thinking, so it does not grow with the window.
fn compact_at(window: u64) -> u64 {
    match window {
        98_304 => 80_000,
        196_608 => 175_000,
        262_144 => 240_000,
        // Larger windows keep the same headroom.
        _ => window - 22_144,
    }
}

/// The `pi` binary. Default: `~/.local/bin/pi`, because a service's PATH may
/// not have it.
pub fn binary(keys: &Keys) -> Result<PathBuf> {
    let home = std::env::home_dir().ok_or_else(|| anyhow!("no home directory"))?;
    Ok(keys
        .pi_path
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/bin/pi")))
}

/// The OpenAI-compatible URL of the local model server.
pub fn url(keys: &Keys) -> &str {
    keys.pi_url
        .as_deref()
        .unwrap_or("http://localhost:11434/v1")
}

/// The model for `!model` arguments, like `96`, `192 unc`, `unc 262` or
/// `qwen4 unc`.
pub fn parse_model(args: &str) -> Result<String> {
    let known: Vec<&str> = VARIANTS
        .iter()
        .flat_map(|v| v.flavor.split_whitespace())
        .collect();
    let mut size = None;
    let mut flavor: Vec<String> = Vec::new();
    for word in args.split_whitespace() {
        let word = word.to_lowercase();
        if let Some(v) = VARIANTS.iter().find(|v| v.size == word) {
            size = Some(v.size);
        } else if known.contains(&word.as_str()) {
            flavor.push(word);
        } else if word != "normal" {
            bail!("unknown model word `{word}`. {}", usage());
        }
    }
    flavor.sort_unstable();
    flavor.dedup();
    let same_flavor = |v: &&Variant| flavor_words(v.flavor) == flavor;
    // A flavor that exists at one size only needs no size.
    let sizes: Vec<&str> = VARIANTS
        .iter()
        .filter(same_flavor)
        .map(|v| v.size)
        .collect();
    let size = match (size, sizes.as_slice()) {
        (Some(size), _) => size,
        (None, [only]) => only,
        (None, _) => VARIANTS
            .iter()
            .filter(same_flavor)
            .find(|v| v.preferred)
            .map_or("", |v| v.size),
    };
    match VARIANTS.iter().filter(same_flavor).find(|v| v.size == size) {
        Some(v) => Ok(v.name.to_owned()),
        None => bail!(
            "there is no {} variant at {size}. {}",
            flavor.join(" "),
            usage()
        ),
    }
}

/// What `!model` accepts, and which variants do not see images.
pub fn usage() -> String {
    let mut sizes: Vec<&str> = VARIANTS.iter().map(|v| v.size).collect();
    sizes.sort_by_key(|size| {
        VARIANTS
            .iter()
            .find(|v| v.size == *size)
            .map_or(0, |v| v.window)
    });
    sizes.dedup();
    let parts: Vec<String> = sizes
        .iter()
        .map(|size| {
            let flavors: Vec<String> = VARIANTS
                .iter()
                .filter(|v| v.size == *size)
                .map(|v| {
                    let name = if v.flavor.is_empty() {
                        "normal"
                    } else {
                        v.flavor
                    };
                    let mut label = name.to_owned();
                    if !v.vision {
                        label.push_str(", no images");
                    }
                    if !v.note.is_empty() {
                        label.push_str(&format!(", {}", v.note));
                    }
                    label
                })
                .collect();
            format!("`{size}` ({})", flavors.join("; "))
        })
        .collect();
    format!("Sizes and flavors: {}.", parts.join(" · "))
}

/// The model a thread without a choice runs: the bot's own `model` in
/// goniec.toml, else `pi_default_model`, either as an alias or as `!model`
/// words, else `DEFAULT_NAME`. A value goniec cannot read falls back to the
/// default, with a line in the log, so that a typo does not stop the bot.
pub fn default_model(keys: &Keys, nick: &str) -> String {
    let own = keys.bots.get(nick).and_then(|b| b.model.as_deref());
    let Some(configured) = own.or(keys.pi_default_model.as_deref()) else {
        return default_variant().name.to_owned();
    };
    if let Some(v) = variant(configured) {
        return v.name.to_owned();
    }
    parse_model(configured).unwrap_or_else(|e| {
        eprintln!("goniec: pi_default_model {configured:?} is not a known model ({e:#}); using {DEFAULT_NAME}");
        default_variant().name.to_owned()
    })
}

/// The context window of a model, by name.
pub fn window(model: &str) -> u64 {
    variant(model).unwrap_or_else(default_variant).window
}

/// The conversation's size after a run: the tokens of the last assistant
/// message of an `agent_end` event.
pub fn context_tokens(event: &Value) -> Option<u64> {
    event["messages"]
        .as_array()?
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")?["usage"]["totalTokens"]
        .as_u64()
}

/// pi's `models.json`: every variant, on the local server.
fn models_json(keys: &Keys) -> Value {
    let models: Vec<Value> = VARIANTS
        .iter()
        .map(|v| {
            let input = if v.vision {
                json!(["text", "image"])
            } else {
                json!(["text"])
            };
            json!({
                "id": v.name,
                "input": input,
                "contextWindow": v.window,
                // A quarter of the window, but not hundreds of thousands
                // of tokens for one answer on the largest ones.
                "maxTokens": (v.window / 4).min(65_536),
            })
        })
        .collect();
    json!({ "providers": { PROVIDER: {
        "baseUrl": url(keys),
        "api": "openai-completions",
        "apiKey": "local",
        "models": models,
    } } })
}

/// pi's `settings.json`: per-model compaction. Ollama answers an over-long
/// prompt with an error since 0.40, not by cutting it, so compaction must
/// start in time. pi compacts and retries on that error too.
fn settings_json() -> Value {
    let overrides: serde_json::Map<String, Value> = VARIANTS
        .iter()
        .map(|v| {
            (
                format!("{PROVIDER}/{}", v.name),
                json!({ "reserveTokens": v.window - compact_at(v.window) }),
            )
        })
        .collect();
    json!({ "compaction": { "modelOverrides": overrides } })
}

/// The provider name in `models.json`.
pub const PROVIDER: &str = "local";

/// The files a pi process needs.
pub struct Setup {
    /// `PI_CODING_AGENT_DIR`: goniec's own, not `~/.pi`.
    pub agent_dir: PathBuf,
    pub gate: PathBuf,
}

/// Write pi's config and the gate. Each start rewrites them, so a session
/// cannot leave a changed gate behind for the next one.
pub fn prepare(keys: &Keys) -> Result<Setup> {
    let root = inbox::state_dir()?.join("pi");
    let agent_dir = root.join("agent");
    fs::create_dir_all(&agent_dir)?;
    write_file(&root.join("gate.ts"), GATE_EXTENSION.as_bytes())?;
    write_file(
        &agent_dir.join("models.json"),
        serde_json::to_string_pretty(&models_json(keys))?.as_bytes(),
    )?;
    write_file(
        &agent_dir.join("settings.json"),
        serde_json::to_string_pretty(&settings_json())?.as_bytes(),
    )?;
    Ok(Setup {
        gate: root.join("gate.ts"),
        agent_dir,
    })
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// The prompt command, with images in pi's form.
pub fn prompt_line(prompt: &str, images: &[Value]) -> Value {
    let images: Vec<Value> = images
        .iter()
        .map(|block| {
            json!({
                "type": "image",
                "data": block["source"]["data"],
                "mimeType": block["source"]["media_type"],
            })
        })
        .collect();
    if images.is_empty() {
        json!({ "type": "prompt", "message": prompt })
    } else {
        json!({ "type": "prompt", "message": prompt, "images": images })
    }
}

/// The text of the last assistant message of an `agent_end` event, and the
/// error if that message failed.
pub fn answer(event: &Value) -> (String, Option<String>) {
    let messages = event["messages"].as_array().map_or(&[][..], Vec::as_slice);
    let Some(last) = messages.iter().rev().find(|m| m["role"] == "assistant") else {
        return (String::new(), None);
    };
    let text: Vec<&str> = last["content"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|c| c["type"] == "text")
        .filter_map(|c| c["text"].as_str())
        .collect();
    let error = (last["stopReason"] == "error").then(|| {
        last["errorMessage"]
            .as_str()
            .unwrap_or("the model answered with an error")
            .to_owned()
    });
    (text.join("\n").trim().to_owned(), error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Keys {
        toml::from_str("site = 'https://z'\nowner_email = 'o@z'\n").unwrap()
    }

    #[test]
    fn models() {
        assert_eq!(parse_model("96").unwrap(), "qwen3.8-27b-96k-mtp-imggpu");
        assert_eq!(parse_model("192").unwrap(), "qwen3.8-27b-192k-mtp-imggpu");
        assert_eq!(parse_model("262").unwrap(), "qwen3.8-27b-262k-mtp-noimg");
        assert_eq!(
            parse_model("96 unc").unwrap(),
            "qwen3.8-27b-unc-96k-mtp-imggpu"
        );
        assert_eq!(
            parse_model("UNC 262").unwrap(),
            "qwen3.8-27b-unc-262k-mtp-imggpu"
        );
        assert_eq!(
            parse_model("oblit").unwrap(),
            "qwen3.8-27b-oblit-192k-mtp-noimg"
        );
        assert!(parse_model("96 oblit").is_err());
        assert!(parse_model("large").is_err());
        assert_eq!(
            default_model(&keys(), "qwen"),
            "qwen4-swift-35b-a3b-96k-imggpu"
        );
        assert_eq!(
            parse_model("swift").unwrap(),
            "qwen4-swift-35b-a3b-96k-imggpu"
        );
        assert_eq!(
            parse_model("96 swift").unwrap(),
            "qwen4-swift-35b-a3b-96k-imggpu"
        );
        assert!(parse_model("192 swift").is_err());
        assert_eq!(
            parse_model("unc").unwrap(),
            "qwen3.8-27b-unc-192k-mtp-imggpu"
        );
        assert!(usage().contains("`96` (swift; qwen4 unc; normal; unc)"));
        assert!(usage().ends_with(
            "`1m` (glimmer, no images, no VRAM left for Jellyfin; glimmer unc, no images, no VRAM left for Jellyfin)."
        ));
        assert_eq!(
            parse_model("glimmer").unwrap(),
            "muse-glimmer-1.5-30b-768k-dflash-imggpu"
        );
        assert_eq!(
            parse_model("unc glimmer 1m").unwrap(),
            "muse-glimmer-1.5-30b-unc-1m-dflash-noimg"
        );
        assert!(parse_model("glimmer 96").is_err());
        assert_eq!(
            parse_model("qwen4 unc").unwrap(),
            "qwen4-35b-a3b-unc-96k-imggpu"
        );
        assert_eq!(
            parse_model("UNC qwen4").unwrap(),
            "qwen4-35b-a3b-unc-96k-imggpu"
        );
        assert_eq!(
            parse_model("unc 96").unwrap(),
            "qwen3.8-27b-unc-96k-mtp-imggpu"
        );
        assert!(parse_model("qwen4").is_err());
        assert!(usage().contains("`262` (normal, no images; unc; oblit, no images)"));
    }

    #[test]
    fn the_default_comes_from_the_config() {
        let mut k = keys();
        k.pi_default_model = Some("qwen3.8-27b-unc-96k".into());
        assert_eq!(default_model(&k, "qwen"), "qwen3.8-27b-unc-96k-mtp-imggpu");
        k.pi_default_model = Some("192 unc".into());
        assert_eq!(default_model(&k, "qwen"), "qwen3.8-27b-unc-192k-mtp-imggpu");
        k.bots.insert(
            "glimmer".into(),
            crate::keys::Bot {
                user_id: 29,
                email: "g@z".into(),
                api_key: "x".into(),
                dir: None,
                model: Some("glimmer".into()),
            },
        );
        assert_eq!(
            default_model(&k, "glimmer"),
            "muse-glimmer-1.5-30b-768k-dflash-imggpu"
        );
        assert_eq!(default_model(&k, "qwen"), "qwen3.8-27b-unc-192k-mtp-imggpu");
        k.pi_default_model = Some("no such model".into());
        assert_eq!(default_model(&k, "qwen"), "qwen4-swift-35b-a3b-96k-imggpu");
    }

    #[test]
    fn old_names_move_to_the_current_ones() {
        assert_eq!(
            current("qwen3.8-27b-unc-96k"),
            "qwen3.8-27b-unc-96k-mtp-imggpu"
        );
        assert_eq!(current("qwen3.8-27b"), "qwen3.8-27b-192k-mtp-imggpu");
        assert_eq!(
            current("qwen3.8-27b-oblit-192k"),
            "qwen3.8-27b-oblit-192k-mtp-noimg"
        );
        assert_eq!(
            current("qwen3.8-27b-96k-mtp-imggpu"),
            "qwen3.8-27b-96k-mtp-imggpu"
        );
        assert_eq!(current("something-else"), "something-else");
    }

    #[test]
    fn glimmer_without_vision_moves_to_the_vision_alias() {
        assert_eq!(
            current("muse-glimmer-1.5-30b-unc-512k-dflash-noimg"),
            "muse-glimmer-1.5-30b-unc-512k-dflash-imggpu"
        );
        assert_eq!(
            parse_model("glimmer unc 512").unwrap(),
            "muse-glimmer-1.5-30b-unc-512k-dflash-imggpu"
        );
        assert!(vision("muse-glimmer-1.5-30b-unc-512k-dflash-imggpu"));
        assert!(!vision("muse-glimmer-1.5-30b-1m-dflash-noimg"));
    }

    #[test]
    fn only_vision_models_take_images() {
        assert!(vision("qwen3.8-27b-unc-96k-mtp-imggpu"));
        assert!(!vision("qwen3.8-27b-262k-mtp-noimg"));
        assert!(!vision("qwen3.8-27b-oblit"));
        assert!(!vision("unknown"));
        let config = models_json(&keys());
        let inputs: Vec<(&str, usize)> = config["providers"][PROVIDER]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["id"].as_str().unwrap(),
                    m["input"].as_array().unwrap().len(),
                )
            })
            .collect();
        assert_eq!(inputs.len(), 16);
        assert!(inputs.contains(&("qwen3.8-27b-262k-mtp-noimg", 1)));
        assert!(inputs.contains(&("qwen3.8-27b-unc-262k-mtp-imggpu", 2)));
    }

    #[test]
    fn compaction_matches_the_chat() {
        let settings = settings_json();
        let reserve = |model: &str| {
            settings["compaction"]["modelOverrides"][format!("{PROVIDER}/{model}")]["reserveTokens"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(98_304 - reserve("qwen3.8-27b-unc-96k-mtp-imggpu"), 80_000);
        assert_eq!(196_608 - reserve("qwen3.8-27b-192k-mtp-imggpu"), 175_000);
        assert_eq!(
            262_144 - reserve("qwen3.8-27b-oblit-262k-mtp-noimg"),
            240_000
        );
        assert_eq!(reserve("muse-glimmer-1.5-30b-768k-dflash-imggpu"), 22_144);
    }

    #[test]
    fn answers() {
        let event = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "hm" },
                { "type": "text", "text": " done " },
            ] },
        ] });
        assert_eq!(answer(&event), ("done".to_owned(), None));
        let failed = json!({ "messages": [
            { "role": "assistant", "content": [], "stopReason": "error", "errorMessage": "boom" },
        ] });
        assert_eq!(answer(&failed), (String::new(), Some("boom".to_owned())));
    }

    #[test]
    fn context_sizes() {
        assert_eq!(window("qwen3.8-27b-96k-mtp-imggpu"), 98_304);
        assert_eq!(window("qwen3.8-27b-unc-262k-mtp-imggpu"), 262_144);
        assert_eq!(window("qwen3.8-27b-192k"), 196_608);
        assert_eq!(window("unknown"), 98_304);
        let event = json!({ "messages": [
            { "role": "assistant", "usage": { "totalTokens": 10 } },
            { "role": "assistant", "usage": { "totalTokens": 2651 } },
            { "role": "toolResult" },
        ] });
        assert_eq!(context_tokens(&event), Some(2651));
        assert_eq!(context_tokens(&json!({})), None);
    }

    #[test]
    fn images_change_form() {
        let block = json!({ "type": "image", "source": {
            "type": "base64", "media_type": "image/png", "data": "QQ==",
        } });
        let line = prompt_line("look", &[block]);
        assert_eq!(line["images"][0]["mimeType"], "image/png");
        assert_eq!(line["images"][0]["data"], "QQ==");
        assert!(prompt_line("look", &[]).get("images").is_none());
    }
}
