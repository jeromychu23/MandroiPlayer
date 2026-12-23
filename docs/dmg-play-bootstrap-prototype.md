# MandroiPlayer 單一 DMG 與 Google Play 啟動原型技術說明與公開 Runtime 評估

> **性質聲明**：本文件對應 **可本機驗證開發原型**，明確區分「本機開發驗證已達成項目」與「全新 Mac 零依賴公開分發未通過項目」。**本階段不代表 P0 授權閘門放行，亦不可作為公開 GitHub Release 直接對外發布。**

---

## 1. 本原型已實作與可本機驗證範圍

1. **原生 `MandroiPlayer.app` 與單一 `MandroiPlayer.dmg` 建置管線（`scripts/build_dmg.sh`）**：
   - 從原始碼離線編譯原生 macOS `arm64` 執行檔，於 `codesign` 之前打包自有 MIT `LICENSE`、完整第三方開源聲明與授權原文目錄（`Contents/Resources/third_party/`，含 `inventory.json`、`THIRD_PARTY_NOTICES.md`、116 個一般依賴去重授權原文、7 項內嵌資源與 Rust 標準函式庫／工具鏈聲明）、`Info.plist`（含版本號、來源 Git commit SHA、工作樹 clean/dirty 狀態與建置通道）、應用程式圖示與 `Applications` 捷徑為單一 `dist/MandroiPlayer.dmg`。其中 `MandroiPlayer.app` 僅作 Ad-hoc 簽章（無 Apple Developer ID 憑證），`MandroiPlayer.dmg` 維持未簽章（unsigned），整體未經 Apple 公證（not notarized）亦未 staple ticket。
   - 於本機 `dist/build-manifest.json` 寫入版本追溯、簽章公證實況與第三方開源檔雜湊表（`app_version`、`source_commit`、`git_dirty`、`dmg_size_bytes`、`dmg_sha256`、`executable_sha256`、`signing_and_notarization`、`third_party`、依賴清單與本機／公開版差別），全數產物維持於 `.gitignore` 排除的 `dist/` 內，不提交至公開 repo。
2. **Finder 極簡環境冷啟動（`src/runtime.rs`）**：
   - 不依賴互動式 shell `PATH`（例如 zsh / Homebrew profile）。
   - 依序探測：(a) `MandroiPlayer.app/Contents/Resources/runtime`（預留給未來合法內建 runtime）、(b) `MANDROIPLAYER_SDK_ROOT` / `ANDROID_HOME` / `ANDROID_SDK_ROOT`、(c) 標準 `$HOME/Library/Android/sdk` 與 `$HOME/Android/Sdk`。
   - 若命中本機開發 SDK，介面與 CLI 均明確標示為「**本機開發環境（僅供本機驗證，非零依賴公開分發）**」。
3. **受管隔離裝置與安全目標辨識（`src/instance.rs`、`src/lifecycle.rs`）**：
   - 專屬隔離資料目錄（預設 `~/Library/Application Support/MandroiPlayer/avd`，可透過 `MANDROIPLAYER_HOME` 或 `--data-dir` 覆寫），程式碼層強制拒絕指向 `~/.android` 或 `~/.android/avd`，且對所有受管寫入與清鎖路徑檢查防符號連結逃逸（`SYMLINK_ESCAPE_REJECTED`）。
   - 啟動、關機與復原透過跨行程原子互斥鎖（`.op.lock`）防止 GUI/CLI 併發重疊啟動；鎖檔損毀或 ADB 逾時絕不誤判為實例已死。
   - 每次具副作用操作前強制執行**四維身分核對**：`instance_uid`、受管 canonical 資料目錄／AVD 路徑、OS 行程 `PID + lstart + 命令列`、以及 ADB `serial + emu avd name + emu avd path`；任一不符立即拒絕操作，停止未確認退出時保留鎖檔。
   - 支援首次建立橫向無外框 Google Play AVD（無須 `avdmanager`）並固定綁定所選系統映像（不因 SDK 新增新版映像而自動替換）；重連既有執行中 VM 時允許遊戲／商店／Launcher 在前景並保留運行狀態，CLI 失敗不順手關閉既有 VM；進階操作恢復自訂尺寸、直向／橫向、還原顯示、安裝 APK、導航鍵與全螢幕切換（僅限驗明身分之受管裝置）。
   - 原 Orbit 原型之手動 SDK 引導與 `create_play_avd` 建機入口已由自動結構化缺件診斷與首次隔離自動建機流程取代（詳見 `README.md` 對照表）。
4. **真實分階段就緒探測與 Google Play 開啟流程（`src/lifecycle.rs`、`src/main.rs`）**：
   - 依序實測驗證：(1) ADB 上線與安全目標身分核對 → (2) `sys.boot_completed=1` 且套件服務回應 → (3) Launcher 主畫面（HOME）焦點就緒 → (4) `com.android.vending`（Play 商店）與 `com.google.android.gms`（Play 服務）皆已安裝且啟用 → (5) 喚起 Google Play 商店並核驗商店／登入頁進入前景。
   - 流程嚴格不存取或輸入帳號密碼，不代使用者同意任何條款。

---

## 2. 本機開發驗證依賴清單（未打包進 DMG）

以下元件僅於開發者本機供開發與端對端驗證使用，**未包含於 `MandroiPlayer.dmg`**：

| 元件 | 用途 | 本機來源定位方式 | 是否內含於 DMG |
| --- | --- | --- | --- |
| macOS Apple Silicon + `Hypervisor.framework` | 原生 ARM64 硬體虛擬化 | 宿主作業系統內建 | 否（系統內建） |
| Android SDK `platform-tools/adb` | 受管裝置 ADB 探測與控制 | Finder 安全探測本機 SDK | 否（僅本機開發依賴） |
| Android SDK `emulator/emulator`（`arm64`） | 執行受管 Android 虛擬機 | Finder 安全探測本機 SDK | 否（僅本機開發依賴） |
| ARM64 `google_apis_playstore` 系統映像 | 提供 Android 作業系統、Play 商店與 Play 服務 | 自動偵測本機最高可用 API Play 映像 | 否（受限專有映像，禁未授權再散佈） |

---

## 3. 全新 Mac 自動準備合法 Runtime（含 Google Play）公開路徑評估

| 候選公開路徑 | 技術可行性 | 授權與合規狀態 | 結論與當前阻塞 |
| --- | --- | --- | --- |
| **路徑 1：單一離線 DMG 直接內含開源引擎 + 含 Google Play 之 ARM64 系統映像** | 技術架構已預留 `Contents/Resources/runtime` 探測介面。 | **阻塞（未通過）**：Google Play 商店與 Google Play Services（GMS）不屬 AOSP，官方頁面明示須另獲 Google 授權；Android SDK `google_apis_playstore` 映像受 `android-sdk-arm-dbt-license` §§3.1 / 3.4 限制（限應用開發、禁止未獲授權複製與再散佈）。 | 取得明確合法 GMS / Play 映像再散佈與日常使用授權前，**不可**將受限映像打包進公開 DMG。 |
| **路徑 2：首次啟動時由使用者於本機自行接受官方條款並下載官方 SDK／映像** | 技術上可透過 `sdkmanager` 或引導安裝達成，且不涉及第三方重包散佈。 | **部分阻塞**：(a) 無法免連網離線首次啟動；(b) Android SDK Terms §3.1 仍限於開發相容 Android 應用，無法作為一般消費性日常遊玩之明確公開授權依據。 | 僅適合作為「開發者自備官方 SDK 輔助環境」，不等同消費級零依賴公開產品。 |
| **路徑 3：單一離線 DMG 內含純開源引擎（QEMU / Cuttlefish / Virtualization.framework）+ 自建純 AOSP ARM64 + Apache-2.0 ADB** | 開源授權可行（履行 Apache-2.0 / GPLv2 / LGPL-2.1 義務）。 | **不符第一版產品需求**：純 AOSP 不含 Google Play 商店與 Google Play Services；嚴禁以自行抽取 GMS 或非官方套件規避。 | 僅於未來明確放棄 Google Play 依賴時才成立。 |

---

## 4. 明確邊界結論（本機開發原型 vs. 公開發布）

- **自有原始碼授權與啟動器第三方開源聲明範圍**：MandroiPlayer 自有原始碼採 **MIT License**（詳見 [LICENSE](../LICENSE) 與 `MandroiPlayer.app/Contents/Resources/LICENSE`）；啟動器本身所連結之 116 個鎖定一般依賴套件（含 AccessKit 鎖定版本 `AUTHORS` 與 `LICENSE.chromium` 原始署名）、7 項內嵌資源（4 個字型含 TTF 內嵌版權聲明、`eframe` 預設圖示與 2 個 `egui_glow` 着色器）及 Rust 標準函式庫／工具鏈聲明均依獨立權威來源鎖 [scripts/third_party_pinned_sources.json](../scripts/third_party_pinned_sources.json) 收錄於 [third_party/THIRD_PARTY_NOTICES.md](../third_party/THIRD_PARTY_NOTICES.md) 與 [third_party/inventory.json](../third_party/inventory.json)，並隨附打包進 `MandroiPlayer.app/Contents/Resources/third_party/`（共 103 檔）。清冊清楚區分「上游摘要（`upstream-summary`）」、「實際選用條款（`chosen_license`）」與「通用範本（`generic-template`，不偽造替代原文）」，且離線重驗須具備本機 Cargo crate 快取、rustc sysroot 與符合權威雜湊之上游原文快取。**MIT 僅適用於 MandroiPlayer 自有原始碼，上述第三方開源聲明亦僅涵蓋啟動器自身開源依賴，絕不適用於亦不涵蓋外部 Android SDK / Emulator / ADB、Android 系統映像或 Google Play / GMS**。
- **已驗證（本機開發原型）**：單一 DMG 封裝與掛載、Finder 極簡 `PATH` 冷啟動探測、隔離裝置首次建立與重開、安全目標辨識與多裝置隔離、真實開機／HOME／Google Play 商店與服務就緒檢查、開啟 Play 商店前景驗證、安全關機與異常殘留復原。
- **未通過／阻塞（非 P0 放行，不可現在發布 GitHub Release）**：
  1. 全新乾淨 Mac 零依賴（免預裝 SDK）直接啟動含 Google Play 之合法 runtime 仍受限於 Google Play / GMS 與系統映像授權，**尚未解決**。
  2. 公開發佈所需的 Apple Developer ID 正式程式碼簽章與 Notarization 尚未執行（目前 `MandroiPlayer.app` 僅 Ad-hoc 簽章、`MandroiPlayer.dmg` 未簽章、整體未公證亦未 staple ticket）。
  3. 上游第三方開源授權原文缺口尚未於鎖定依賴版本解決（`dispatch 0.2.0` 於 `.crate` 與上游 GitHub 均無任何 `LICENSE` 檔；部分較新 `madsmtm/objc2` 鎖定 commit 僅附 `LICENSE.md` 摘要而非獨立完整條文），須於公開發布前處置（例如替換／升級具完整上游授權原文之依賴版本或確認法務處置）。
  4. 乾淨實體 Mac 離線安裝與完整商店登入安裝遊戲流程仍待上述授權條件解決後方可進入。
