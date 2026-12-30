# NOTICE / 署名与许可说明

本文件随插件二进制安装包分发，完整项目说明与源码亦见插件发布仓库。

## 业务规则与协议事实（上游 MIT）

- [`magpie-inscode`](https://github.com/KmBase/magpie-inscode)（MIT，Copyright (c) 2026 magpie-inscode contributors）：
  OAuth 会话端点、轮询状态、`codingPlan` / `supportModels` / `buckets` 字段含义与 5 小时额度窗口筛选等业务规则来源；
  其上游协议事实来自 `inscode2api`（`signer.py`、`config.py` 等对 InsCode 客户端 `signer.rs` 的逆向核对）。
- MIT 许可声明：
  Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions: The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
  THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED.
- 完整 MIT 原文见同目录 `magpie-inscode-MIT.txt`。

## WASM SDK 与宿主插件架构（AGPL-3.0-only）

- 静态链接 `ProvidersPlugin/Agent2Providers` 的 `agent2api-wasm-sdk`（`AGPL-3.0-only`），并改编参考了其官方示例插件 `atomcode`（`AGPL-3.0-only`）的工程结构与部分模块。
- 因此本插件整体以 `AGPL-3.0-only` 分发（全文见同目录 `AGPL-3.0.txt`）。公开分发时请同步公开对应版本源码仓库。

## 免责声明

InsCode、CSDN、taotoken 为各自权利人的商标；本插件为非官方兼容实现，与上述主体无隶属或认可关系。
上游接口和免费策略可能随时变化，请仅使用本人账号。`verified` 在真实账号全链路验收前保持 `false`。
