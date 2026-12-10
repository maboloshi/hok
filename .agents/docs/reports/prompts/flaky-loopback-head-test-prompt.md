# 提示词：修掉 `head_url_sends_the_checkurls_header_contract` 的反复失败（回环 HEAD 被代理劫持）

> **用法**：在新会话里把本文件作为首要输入（`@.agents/docs/reports/prompts/flaky-loopback-head-test-prompt.md`）。
> 这是一份**自包含**交接：新会话没有本议题的历史上下文，证据与命令都写在这里。
> **前置加载的 skill**：`investigate-first`、`proactive-review`、`hok-code-organization`、`hok-rust-gate-practice`、`git-commit-practice`、`token-efficient-processing`。
> **状态**：未开工（2026-12-10 记录）。根因范围已收敛到「环境代理 + 回环请求」，修复方案尚未选定。

---

## 0. 一句话目标

让 `cargo test -p libscoop --lib` 在本机**带 `HTTP_PROXY`/`HTTPS_PROXY` 环境**下连续跑也稳定全绿，并决定是「测试不要走代理」还是「hok 自身对回环地址不走代理」——**不靠重跑用例掩盖**。

## 1. 现象与复现

```powershell
cd hok
$env:RUSTC_WRAPPER = ''
cargo test -p libscoop --lib          # 全量并行：约 50%~75% 概率出现 1 个失败
```

失败项固定是 `network::tests::head_url_sends_the_checkurls_header_contract`
（`crates/libscoop/src/network.rs`，断言 `result.status_code == 200`）。

- **单跑必过**：`cargo test -p libscoop --lib network::tests::head_url_sends_the_checkurls_header_contract` → ok。
- **与本议题无关**：在基线提交 `05b8b74` 的独立 worktree 上跑 3 次，同一用例失败 2 次（932 passed / 1 failed / 9 ignored），说明它在下载链路四个提交（`00637c8`/`f7f6350`/`774dadc`/`8e48e96`）落地**之前就已存在**。
- **确定性实验（关键）**：

  ```powershell
  # A：带本机环境代理（HTTP_PROXY=http://127.0.0.1:<port> 等已设置）
  cargo test -p libscoop --lib     # 2/3 次失败

  # B：清掉代理环境 + NO_PROXY 覆盖回环
  $env:HTTP_PROXY=''; $env:HTTPS_PROXY=''; $env:ALL_PROXY=''; $env:NO_PROXY='127.0.0.1,localhost'
  cargo test -p libscoop --lib     # 3/3 次全绿（935 passed）
  ```

  ⇒ 根因范围：**`reqwest` 读取进程环境代理，把发往 `127.0.0.1:<随机端口>` 的 HEAD 交给了代理**（本机的 DSH 策略代理对回环目标不回 200，或直接拒绝），于是 `HeadResult.status_code != 200`。

## 2. 相关代码（读这几处即可）

| 位置 | 作用 |
|---|---|
| `crates/libscoop/src/network.rs` 的 `#[cfg(test)] mod tests` → `capture_one_request` | 回环单次请求夹具（`TcpListener::bind("127.0.0.1:0")`，只 accept 一次） |
| 同文件 `session_with_private_hosts` / `session_with_private_referer` | 测试用 `Session`（配置里**没有**设 `proxy`） |
| 同文件 `head_url` → `session.network().head(...)` | 被测路径；超时参数 5s |
| `crates/libscoop/src/internal/network.rs` `build_client_with_redirects` | 唯一建 client 处：`Proxy::all(opts.proxy)`（仅在 config 有代理时）+ `connect_timeout`/`read_timeout` |
| `crates/libscoop/src/session.rs` `Session::network()` | 建 `RealNetwork`（含 client 缓存、per-host 信号量、`max_connections_per_host`） |

注意：`reqwest` 默认会读 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 环境变量；`build_client_with_redirects` **没有**调用 `.no_proxy()`，也没有给回环地址加例外。

## 3. 候选方案（需先报告再动手）

| 方案 | 内容 | 代价 / 风险 |
|---|---|---|
| **A. 产品侧：回环不走代理**（推荐评估） | `build_client_with_redirects` 里给显式代理加 `Proxy::all(p).no_proxy(NoProxy::from_string("127.0.0.1,localhost,::1"))`，并在没有任何显式代理时也 `builder.no_proxy()`?（后者会禁掉环境代理，需权衡：hok 是否本就该遵循环境代理） | 改动集中在一个函数；要给「回环 + 环境代理」加回归测试；**必须先对照官方 Scoop**（`lib/download.ps1` `setup_proxy` 用全局 `DefaultWebProxy`，回环是否绕过）并登记是否需要偏离 |
| **B. 测试侧：测试会话禁用代理** | 给 `session_with_private_hosts` 的配置加 `"proxy": "none"`，并确认 reqwest 不再读环境代理（若仍读，需要 A 的 `no_proxy` 或测试内 ClientBuilder 覆盖） | 只动测试；但进程环境是共享的，**不能**在测试里 `set_var/remove_var`（并行用例竞争） |
| **C. 夹具侧：加固回环服务器** | 让 `capture_one_request` 的监听器接受多次连接并只记录第一条完整请求、用互斥量串行化 | 只缓解症状，不解决「请求真的被代理劫持」；**不推荐单独使用** |
| **D. 受控降级（不推荐）** | 测试里断言 `status_code == 200` 改为「请求头契约成立即可」 | 掩盖真实失败路径，违反 `no-patchwork-fixes` |

## 4. 约束（务必遵守）

- **先调研后动手**（`investigate-first`）：先给「现象 + file:line 证据 + A/B/C/D 选项与代价 + 推荐 + 影响面」报告，等用户拍板再改。
- **不要**用 `--test-threads=1` 或「重跑一次就绿」作为修复；本机 CI 环境（带代理）必须能反复通过。
- **不要**在测试里改进程级环境变量（并行测试共享进程）。
- 若选 A，必须对照官方 Scoop 的代理语义并在 devlog 登记（有意的行为偏离要写理由）。
- 门禁：`rustfmt --edition 2024 --check <改动文件>`、`cargo clippy --workspace --all-targets --no-deps`、`cargo test --workspace`；提交按主题一条，显式 `git add`，消息写文件后 `git commit -F`。

## 5. 验收标准

1. 在本机**保留** `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 的情况下，`cargo test -p libscoop --lib` 连跑 **10 次全部全绿**（记录次数与结果）。
2. 新增回归测试能钉住根因：例如把 `config` 的 `proxy` 指向一个**必然连不上**的端口（`http://127.0.0.1:1`），断言回环 HEAD 仍然成功——若产品侧选择不回环走代理，这条测试同时证明该行为；若只修测试，则用等效的会话级覆盖。
3. `cargo test --workspace` 无新增失败；已知的 `network::tests::head_url_sends_the_checkurls_header_contract` 在 10 次里 0 次失败。
4. devlog 一条（根因 + 选了哪个方案 + 为什么），随代码提交。

## 6. 参考

- 本议题历史：`dev` 上 `00637c8`/`f7f6350`/`774dadc`/`8e48e96`（下载链路改造）与本次失败无关，别回滚它们。
- 记忆库已有条目：`hok 全量测试在本机有已知 flake：head_url_sends_the_checkurls_header_contract`（含同样的实验结论），本文件是它的可执行版本。
- 官方 Scoop 本地副本：`../Scoop/`（`lib/download.ps1` 的 `setup_proxy`、`lib/core.ps1`）。
