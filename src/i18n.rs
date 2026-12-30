//! zh / en 用户可见文案（登录方式标签与说明）。

use agent2api_wasm_sdk::{json, Value};

pub fn login_methods(mut methods: Value, locale: &str) -> Value {
    let english = locale.starts_with("en");
    let labels: [&str; 2] = if english {
        ["InsCode sign-in (browser)", "Fill in API Key manually"]
    } else {
        ["InsCode 浏览器登录", "手动填写 API Key"]
    };
    let instructions: [&str; 2] = if english {
        [
            "Complete the sign-in on the opened InsCode authorization page, then come back here and wait a few seconds.",
            "Paste the API Key to add the account; supply the signing key (key_id + sign_key) as well so chat requests pass the gateway signature check.",
        ]
    } else {
        [
            "在打开的 InsCode 授权页完成登录；完成后回到这里等待几秒即可。",
            "填写 API Key 即可添加账号；补齐签名密钥（key_id + sign_key）后对话请求才能通过网关签名校验。",
        ]
    };
    if let Some(list) = methods["methods"].as_array_mut() {
        for (index, method) in list.iter_mut().enumerate() {
            if let Some(label) = labels.get(index) { method["label"] = json!(*label); }
            if let Some(text) = instructions.get(index) { method["instructions"] = json!(*text); }
        }
    }
    methods
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_distinct_strings_for_host_login_method_parser() {
        for locale in ["zh-CN", "en", "en-US", "ja"] {
            let out = login_methods(json!({ "methods": [
                { "methodIndex": 0, "type": "oauth", "label": "a" },
                { "methodIndex": 1, "type": "api", "label": "b" },
            ] }), locale);
            let list = out["methods"].as_array().unwrap();
            let first = list[0]["label"].as_str().expect("label 必须是字符串");
            let second = list[1]["label"].as_str().expect("label 必须是字符串");
            assert!(!first.is_empty() && !second.is_empty() && first != second);
            assert!(list[0]["instructions"].as_str().is_some());
            assert!(list[1]["instructions"].as_str().is_some());
            assert_eq!(list[0]["methodIndex"], 0);
            assert_eq!(list[1]["methodIndex"], 1);
        }
    }

    #[test]
    fn english_labels_use_expected_text() {
        let out = login_methods(json!({ "methods": [
            { "label": "x" }, { "label": "y" }
        ] }), "en-US");
        assert_eq!(out["methods"][0]["label"], "InsCode sign-in (browser)");
        assert_eq!(out["methods"][1]["label"], "Fill in API Key manually");
    }
}
