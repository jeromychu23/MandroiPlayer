# MandroiPlayer

原生 macOS（Apple Silicon）受管 Android 啟動器與 Google Play 就緒驗證工具（**目前為可本機驗證開發原型，非公開發布版、非 P0 放行**）。

## 1. 目前狀態與本機開發版 vs 公開發布版差別

| 面向 | 本機開發原型（本分支可驗證範圍） | 未來公開發布版（GitHub Releases，尚未放行） |
| --- | --- | --- |
| **單一 DMG 封裝** | 可從原始碼重建原生 `MandroiPlayer.app` 與單一 `MandroiPlayer.dmg`（輸出至本機 `dist/`，不提交入版控）。 | 須通過全部階段驗收後再由專案負責人正式發佈，並具備 Apple Developer ID 簽章與公證。 |
| **Runtime 來源** | 以 Finder 安全路徑探測（不依賴 shell `PATH`）使用**本機開發環境 Android SDK**，不將受限 SDK / 系統映像 / GMS 打包進 `.dmg`。 | 須先解決全新 Mac 自動取得合法且可免費日常使用之 Android + Google Play (GMS) runtime 的授權阻塞（詳見 [docs/dmg-play-bootstrap-prototype.md](docs/dmg-play-bootstrap-prototype.md)）。 |
| **隔離裝置安全** | 強制使用專屬隔離 `ANDROID_AVD_HOME` 與 `mandroiplayer-isolated-*` 前綴，絕不讀寫或控制使用者既有的 `~/.android/avd` 或其他模擬器／實體機。 | 同左，並延伸至乾淨實體 Mac 端對端驗證。 |
| **簽章與公證** | `MandroiPlayer.app` 僅採 Ad-hoc 簽章（`codesign --sign -`，無 Apple Developer ID 憑證、未通過 Gatekeeper `spctl`）；`MandroiPlayer.dmg` **未簽章（unsigned）**；整體**未公證（not notarized）亦未 staple ticket**，僅供本機開發驗證。 | 需以 Apple Developer ID 簽章 `.app` 與 `.dmg`，並完成 Apple Notarization 與 ticket stapling。 |

## 2. 本機開發驗證前置需求

- **硬體與系統**：macOS Apple Silicon（`arm64`），具備可用之 `Hypervisor.framework`、Xcode Command Line Tools（`codesign`、`hdiutil`、`sips`、`iconutil`）與 Rust toolchain（`cargo` / `rustc`）。
- **本機開發 Android SDK（僅供本機驗證，未打包進 DMG）**：
  - `platform-tools/adb`
  - `emulator/emulator`（macOS `arm64`）
  - 至少一組官方 ARM64 Google Play 系統映像（`system-images/android-*/google_apis_playstore/arm64-v8a`，須含 `system.img`、`kernel-ranchu`、`ramdisk.img`）
  - 預設自動探測 `$HOME/Library/Android/sdk`（或透過 `MANDROIPLAYER_SDK_ROOT` / `ANDROID_HOME` 指定），**不需要 shell `PATH`**。

## 3. 最小建置與測試指令

```sh
# 1. 編譯檢查與離線單元／回歸測試
cargo check --locked --offline
cargo test --locked --offline

# 2. 離線核對啟動器第三方開源聲明與 Cargo.lock／固定上游來源清單一致性，並執行生成器自檢（16 項正反例，含損毀快取、同步假版本、偽造 VCS/URL/rustc、無依據署名欄位拒收與目標平台 target 雙欄核對）
# （離線重建／核對前置：本機 CARGO_HOME 須已含 Cargo.lock 鎖定套件快取、本機 rustc sysroot 具備 COPYRIGHT-library.html 與 licenses/，以及與 scripts/third_party_pinned_sources.json 相符之上游原文快取）
python3 scripts/generate_third_party_notices.py --check
python3 scripts/generate_third_party_notices.py --test

# 3. 建置原生 MandroiPlayer.app、單一 MandroiPlayer.dmg 與本機版本追溯清單（輸出於 dist/）
./scripts/build_dmg.sh

# 4. 執行驗證器自檢（含 52 項獨立負例與正例測試，涵蓋共用簽章／公證規格完整相等與單欄竄改零執行防線、共用權威第三方核對／同步假版本 99.99.99／偽造 objc2 VCS 與 URL／刪除上游引用／清零缺口／清空字型映射／偽造 rustc commit／無依據署名欄位拒收／目標平台 target 雙欄核對／Cargo.lock 漂移零執行防線、無效/空 manifest 零執行、--probe-runtime 單值鍵與元件一致性契約、掛載來源、截短授權與缺件畫面逾時）
python3 scripts/verify_dmg_bundle.py --test

# 5. 嚴格兩階段驗證 DMG（hdiutil verify、掛載來源、codesign 實檔簽章核對、共用規格之 .app/.dmg 簽章與本機流程未公證宣告完整比對、完整 LICENSE 與 third_party 逐檔 SHA-256 及 Cargo.lock 比對、manifest/Info.plist/執行檔 SHA-256 與 commit 核對，全通過後才執行極簡 Finder PATH 探測與缺件 GUI --screenshot 檢查）
python3 scripts/verify_dmg_bundle.py \
  --dmg dist/MandroiPlayer.dmg \
  --manifest dist/build-manifest.json \
  --expected-commit "$(git rev-parse HEAD)" \
  --require-license \
  --check-missing-runtime-gui

# 6. 驗證 Cargo metadata 之 SPDX 授權欄位
cargo metadata --no-deps --format-version 1

# 7. （選用）直接以掛載或建置後之執行檔在極簡 PATH 下執行隔離裝置冷開機與 Play 就緒驗證
env -i HOME="$HOME" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
  dist/MandroiPlayer.app/Contents/MacOS/MandroiPlayer \
  --bootstrap-play --data-dir /tmp/mandroiplayer-smoke --shutdown-after
```

## 4. 原型功能與舊版 Orbit 入口對照

| 舊版 Orbit 原型入口 | MandroiPlayer 替代入口與安全改進 |
| --- | --- |
| 啟動前手動顯示 Android Studio / SDK Tools 三步驟引導 | 改由 `src/runtime.rs` 於 Finder 極簡 `PATH` 下自動探測並輸出結構化缺件診斷（`MISSING_RUNTIME_ROOT`、`MISSING_EMULATOR`、`MISSING_ADB`、`MISSING_PLAY_IMAGE`）與建議處置。 |
| 手動輸入名稱並呼叫 `sdkmanager` / `avdmanager` 建立 Pixel 7 AVD | 改由 `src/instance.rs` 於首次點選「啟動並開啟 Google Play」時自動在專屬隔離目錄建立橫向無外框 Google Play AVD（不需 `cmdline-tools`，並固定綁定系統映像不隨 SDK 更新偷換）。 |
| 自訂解析度、直向／橫向、還原顯示、安裝 APK、返回／主畫面／最近使用、切換全螢幕 | 保留於「進階操作與診斷」折疊區，且**全數操作強制經四維受管實例身分核對**（絕不控制私人 `~/.android/avd` 或其他模擬器／實體機）。 |

## 5. 授權與第三方邊界

- **自有原始碼授權**：本專案自有原始碼採 **MIT License**，完整授權條文見根目錄 [LICENSE](LICENSE)（打包產出之 `MandroiPlayer.app/Contents/Resources/LICENSE` 亦隨附此自有授權文字）。
- **啟動器第三方開源聲明與隨附原文**：[third_party/THIRD_PARTY_NOTICES.md](third_party/THIRD_PARTY_NOTICES.md)、[third_party/inventory.json](third_party/inventory.json)（對應獨立權威來源鎖 [scripts/third_party_pinned_sources.json](scripts/third_party_pinned_sources.json)，以及 `third_party/licenses/`、`third_party/toolchain/`，打包時於 `codesign` 前完整複製入 `MandroiPlayer.app/Contents/Resources/third_party/` 共 103 檔並納入 `build-manifest.json` 雜湊核對）涵蓋 `aarch64-apple-darwin` release 啟動器之 116 個鎖定一般依賴套件（含 AccessKit 鎖定版本 `AUTHORS` 與 `LICENSE.chromium` 原始署名）、7 項內嵌資源（4 個字型含 TTF 內嵌版權聲明、1 個 `eframe` 圖示與 2 個 `egui_glow` 着色器）以及 Rust 標準函式庫／工具鏈聲明。清冊清楚區分「宣告 SPDX 原式（`OR`/`AND`）」與「實際選用條款（`chosen_license`）」，並明確區分「逐字授權原文（`verbatim-license`）」、「上游作者名單（`upstream-authors`）」、「上游摘要（`upstream-summary`）」與「通用範本（`generic-template`，本專案絕不以範本偽造上游原文）」。上游鎖定版本缺乏獨立全文者（`dispatch 0.2.0` 無上游 LICENSE 檔、7 個較新 `objc2` 鎖定套件僅附 `LICENSE.md` 摘要）已誠實列為公開發布阻塞項，絕不將套件作者推定為版權人或借用別版署名。
- **第三方元件授權邊界**：**MIT 僅適用於 MandroiPlayer 自有原始碼**，且上述 `third_party/` 聲明**僅涵蓋 MandroiPlayer 啟動器自身之開源依賴與內嵌資源**；**絕不適用亦不涵蓋**任何未打包之外部元件——包括本機開發環境 Android SDK / Emulator / ADB、Android 系統映像、Google Play 商店（`com.android.vending`）與 Google Play 服務（`com.google.android.gms` / GMS）。上述外部元件各自受其原有授權與服務條款拘束。

## 6. 相關文件

- [docs/dmg-play-bootstrap-prototype.md](docs/dmg-play-bootstrap-prototype.md)：架構設計、本機開發依賴清單、全新 Mac 公開合法 Runtime 路徑評估與阻塞紀錄。
