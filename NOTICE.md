# NOTICE / 署名与许可说明

本项目是面向 [Agent2API](https://github.com/aimod-cc/Agent2API) 的非官方 **InsCode（taotoken）WASM 提供商插件**。
上游行为与工程来源如下，分发整包按 **AGPL-3.0-only** 提供。

## 1. 协议事实与业务规则来源（MIT）

- [`magpie-inscode`](https://github.com/KmBase/magpie-inscode)（MIT，Magpie 插件）：
  登录会话端点、OAuth 轮询状态机、`codingPlan` / `supportModels` / `buckets` 的字段含义、
  模型回退与 5 小时额度桶筛选等业务事实来源于该项目。其上游协议事实又来自
  [`inscode2api`](https://github.com/HPPC114514/inscode2api)（`config.py`、`signer.py`、
  `upstream.py` 中对 InsCode 客户端 `signer.rs` 的逆向验证与抓包核对）。
- 与上游的差异（补充 `token.refresh`、会话 sid/deviceId 持久化、手动 API Key 表单、
  Agent2API 原生 wallets/windows 字段、严格失败语义等）详见 `README.md`。

`magpie-inscode` 的 MIT 许可证全文见 `licenses/magpie-inscode-MIT.txt`，其版权与许可声明如下：

> MIT License — Copyright (c) 2026 magpie-inscode contributors
>
> Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

## 2. WASM SDK 与插件工程结构来源（AGPL-3.0-only）

- 本项目通过 Git 依赖静态链接 `ProvidersPlugin/Agent2Providers` 的 `agent2api-wasm-sdk`
  （`AGPL-3.0-only`），并经由其 `export_provider!` 宏导出宿主 ABI。
- 各模块的宿主 RPC 分派、`state` CAS 登录状态封装、账号 CAS 刷新框架、模型/用量 JSON 形态、
  首段 `pending` 流缓冲结构等参考并改编了该仓库的官方示例插件 `wasm/atomcode`（同为 `AGPL-3.0-only`），
  并在此基础上进行了大量修复与重写（例如修正 `atomcode` 中也存在的 `credential_scope: "access"` 不兼容值、
  补齐 `usage` 标准字段、接入 `supportModels`、加入 `error_semantics` 等）。
- 因此 `Cargo.toml`、`pack.json` 与项目整体许可均标注为 `AGPL-3.0-only`，完整许可证文本见 `LICENSE`
  与包内 `licenses/AGPL-3.0.txt`。公开分发编译后的 WASM 包时请同步公开对应版本源码仓库。

## 3. 免责声明

InsCode、CSDN、taotoken 为各自权利人的商标。本插件为非官方兼容实现，不隶属于上述任何主体，也未获其认可。
上游接口、OAuth 绑定规则或免费额度策略可能随时变化，使用方式也可能受上游服务条款约束；
请仅使用本人账号并自行承担账号受限风险。`wasm.json` 的 `verified` 在真实账号全链路验收前保持 `false`。
