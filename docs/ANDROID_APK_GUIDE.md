# MCX Mobile — 5 分钟 GitHub 出包 + Tailscale 联调指南

> **双模形态**：`Phone Local`（手机内置 Rust `mcx-core` 独立运行）+ `PC Remote`（遥控电脑 `mcx --serve`）。

---

## 一、5 分钟用 GitHub Actions 产出 APK

1. **把更新后的仓库推送到 GitHub**（或直接进 Actions 页面点 **Run workflow** 手动触发）：
   ```bash
   git add .
   git commit -m "feat: add mcx --serve, mcx-android-ffi, and MCX Mobile dual-mode APK"
   git push origin main
   ```
2. **触发并下载 APK**：
   - 打开 GitHub 仓库 → **Actions** → **Build MCX Mobile APK (arm64-v8a)**（`push` 会自动跑，也可点 **Run workflow** 手动触发）。
   - 等待约 5–8 分钟完成后，在页面底部 **Artifacts** 下载 `mcx-mobile-arm64-apk.zip`，解压得到：
     - `mcx-mobile-arm64.apk`（Release 版，无自定义签名时自动用 debug key 签名，手机可直接安装）
     - `mcx-mobile-arm64-debug.apk`（Debug 版）
3. **（可选）配置正式 Release 签名 Secrets**：
   - 若想正式签名，在 GitHub 仓库 `Settings → Secrets → Actions` 添加 4 个 Secret：`MCX_KEYSTORE_BASE64`、`MCX_KEYSTORE_PASSWORD`、`MCX_KEY_ALIAS`、`MCX_KEY_PASSWORD`。不配也能直接装。

---

## 二、手机端两种模式上手

### 1. Phone Local（手机独立模式，电脑关机也能用）
1. 打开 **MCX Mobile**，顶部胶囊保持在 **Phone**，点右上角齿轮进入设置。
2. 填入你的公网 `Base URL`、`API Key`、`Model`、`API Mode (chat/responses)` 和 `Approval (ask/yolo)` → 点 **保存**。
3. 直接发消息即可在手机沙箱工作区（`filesDir/workspace`）本地运行 `mcx-core`。

### 2. PC Remote（校园网 + Tailscale 遥控电脑）
1. **电脑端和手机端同时打开 Tailscale**，记下电脑的 Tailscale IP（形如 `100.x.y.z`）。
2. **电脑端启动远程服务**（先重新 `cargo build --release` 编译新版 `mcx.exe`）：
   ```powershell
   .\mcx.exe --serve --bind 0.0.0.0:3426
   ```
   终端会打印随机生成的 32 位 `Token` 和一行 `mcx://remote?url=http://<TAILSCALE_IP>:3426&token=...` 配对串（也可用 `--token 你的固定密钥` 固定密码）。
   > 若 Windows 防火墙弹窗，勾选允许专用/公用网络放行 `3426` 端口。
3. **手机端连接**：
   - 顶部胶囊切到 **PC Remote** → 点齿轮 → 填 `PC Server URL`（`http://100.x.y.z:3426`）和 `Bearer Token`（或直接复制配对串点 **粘贴配对串**）。
   - 点 **测试连接**，看到绿色 `✔ 连接成功 (XX ms)` 和电脑当前 `CWD` 即通 → 点 **保存**。
4. **日常操作**：
   - 发普通消息或 `/status`、`/model`、`/diff`、`/undo`、`/mode yolo` 全部直接作用于电脑端 `mcx`。
   - 电脑触发文件修改/Shell 审批或 `ask_user` 时，手机底部自动弹出原生弹窗，不遮挡聊天记录。
   - 运行中可点底部浮动胶囊 **跳过工具**（单工具急停，对话不断）或 **停止**（中止整轮）；发新消息会自动中途插话（Steer）。
   - 校园网偶发切网/休眠断连后，SSE 客户端按 `1s→2s→4s→8s→15s` 自动重连并恢复未处理的审批弹窗。
