//! Checks the bridge between oksyd and the separately distributed Firefox extension.

use std::collections::BTreeSet;

use oksyd::passkeys::FIREFOX_EXTENSION_ID;

#[test]
fn extension_manifest_preserves_the_webauthn_bridge_contract() {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../extensions/firefox/manifest.json")).unwrap();
    assert_eq!(
        manifest["browser_specific_settings"]["gecko"]["id"],
        FIREFOX_EXTENSION_ID
    );
    assert_eq!(
        manifest["permissions"],
        serde_json::json!(["nativeMessaging"])
    );
    assert_eq!(
        manifest["host_permissions"],
        serde_json::json!(["https://*/*", "http://localhost/*"])
    );
    let scripts = manifest["content_scripts"].as_array().unwrap();
    assert!(scripts.iter().any(|script| {
        script["run_at"] == "document_start"
            && script["world"] == "MAIN"
            && script["js"] == serde_json::json!(["webauthn.js"])
    }));
    assert!(scripts.iter().any(|script| {
        script["run_at"] == "document_start"
            && script["world"] == "ISOLATED"
            && script["js"] == serde_json::json!(["content.js"])
    }));
    assert_eq!(manifest["icons"]["16"], "icons/oksyd-small.svg");
    assert_eq!(manifest["icons"]["32"], "icons/oksyd-small.svg");
    assert_eq!(manifest["icons"]["48"], "icons/oksyd.svg");
    assert_eq!(manifest["icons"]["96"], "icons/oksyd.svg");
}

#[test]
fn extension_uses_the_application_brand_icon() {
    assert_eq!(
        include_bytes!("../extensions/firefox/icons/oksyd.svg").as_slice(),
        include_bytes!("../resources/assets/io.oksyd.Oksyd.svg").as_slice()
    );
    assert_eq!(
        include_bytes!("../extensions/firefox/icons/oksyd-small.svg").as_slice(),
        include_bytes!("../resources/assets/io.oksyd.Oksyd-small.svg").as_slice()
    );
}

#[test]
fn extension_sources_keep_origin_abort_and_size_guards() {
    let background = include_str!("../extensions/firefox/background.js");
    let content = include_str!("../extensions/firefox/content.js");
    let page = include_str!("../extensions/firefox/webauthn.js");

    assert!(background.contains("const MAX_REQUEST_BYTES = 512 * 1024"));
    assert!(background.contains("clientVersion: EXTENSION_VERSION"));
    assert!(background.contains("response.hostVersion"));
    assert!(background.contains("versionsAreCompatible"));
    assert!(background.contains("frameUrl.origin !== topUrl.origin"));
    assert!(background.contains("origin: frameUrl.origin"));
    assert!(content.contains("message.operation === \"create\""));
    assert!(content.contains("message.operation === \"get\""));
    assert!(page.contains("CredentialsContainer?.prototype"));
    assert!(page.contains("__oksydPasskeysInstalled"));
    assert!(page.contains("options.signal?.addEventListener(\"abort\""));
    assert!(page.contains("postToExtension({ type: \"cancel\", id })"));
    assert!(page.contains("options.mediation === \"conditional\""));
}

#[test]
fn extension_locales_have_the_same_complete_message_set() {
    let english = extension_messages(include_str!(
        "../extensions/firefox/_locales/en/messages.json"
    ));
    for translation in [
        include_str!("../extensions/firefox/_locales/zh_CN/messages.json"),
        include_str!("../extensions/firefox/_locales/de/messages.json"),
    ] {
        let messages = extension_messages(translation);
        assert_eq!(
            messages.keys().collect::<BTreeSet<_>>(),
            english.keys().collect()
        );
        assert!(messages.values().all(|message| !message.trim().is_empty()));
    }
}

fn extension_messages(catalog: &str) -> std::collections::BTreeMap<String, String> {
    let catalog: serde_json::Value = serde_json::from_str(catalog).unwrap();
    catalog
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), value["message"].as_str().unwrap().to_owned()))
        .collect()
}
