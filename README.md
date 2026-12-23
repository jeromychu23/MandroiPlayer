# MandroiPlayer

原生 macOS（Apple Silicon）受管 Android 啟動器與 Google Play 就緒驗證工具（**本分支涵蓋本機單檔離線自用包與 GitHub 公開交付候選包之建置與驗證，非正式公開發布放行、非 P0 放行**）。

## 1. 三種產物定位與邊界對照

| 面向 | GitHub 公開交付候選包（`dist/MandroiPlayer.dmg`） | 本機單檔離線完整包（`dist/MandroiPlayer-Standalone.dmg`） | 未來正式公開發布版（GitHub Releases，尚未放行） |
| --- | --- | --- | --- |
| **建置腳本與清單** | `./scripts/build_dmg.sh` → `dist/MandroiPlayer.dmg` + `dist/build-manifest.json`（`local-dev-prototype`） | `./scripts/build_standalone_dmg.sh` → `dist/MandroiPlayer-Standalone.dmg` + `dist/standalone-build-manifest.json`（`local-standalone-offline`） | 待全部阻塞解除後正式發布 |
| **是否可公開上傳** | 僅內含 MandroiPlayer 自有 MIT 原始碼與 103 份啟動器開源聲明（**零內含 Android SDK / 系統映像 / GMS**）。 | **嚴禁上傳 GitHub 或對外再散佈**（僅限單一 Apple Silicon Mac 本機離線自用）。 | 須完成全部合規、簽章與公證條件 |
| **Runtime 取得方式** | 1) App 內建「**首次執行環境準備（First-Run Runtime Setup）**」：須由使用者自行勾選同意 `android-sdk-license` 與 `android-sdk-arm-dbt-license` 後，從 Google 官方 Repository 下載、逐檔進行大小與 SHA-1 核實、純 Rust ZIP Zip-Slip／符號連結安全審查，並安裝至受管可寫目錄 `<data_root>/runtime/`；2) 亦支援探測本機既有開發環境 SDK。 | 打包乾淨獨立 `Contents/Resources/runtime/`（`platform-tools`、完整保留 Google 簽章與 `com.apple.security.hypervisor` 之 `emulator`、單一 ARM64 `google_apis_playstore` 系統映像），**零外部符號連結、零私人檔、嚴格禁回退外部 SDK**，預設使用非 5037 專屬 loopback ADB 埠（`5047`）與唯讀 `.app`／可寫資料目錄分離。 | 須解決消費性 Google Play / GMS 授權、Apple Developer ID 簽章公證與上游開源原文缺口 |
| **簽章與公證** | `MandroiPlayer.app` Ad-hoc 簽章；`.dmg` 未簽章；未公證、未 staple。 | 外層 `MandroiPlayer.app` Ad-hoc 簽章（不使用 `--deep`，以保留內建 `emulator` 之 `com.apple.security.hypervisor`）；`.dmg` 未簽章；未公證、未 staple。 | 需 Apple Developer ID 簽章 `.app` 與 `.dmg` + Apple Notarization + ticket stapling |

## 2. 核心功能與誠實限制說明

### 2.1 儲存空間（64 GiB 按需增長 sparse、客體／宿主分列、並存另建與無損擴容邊界）
- **新機預設 64 GiB（65,536 MiB）按需增長（sparse qcow2）**：新建立之受管隔離裝置開機後 Android `/data` 可用約 **~62 GiB**，宿主實體占用僅隨寫入增長（首次開機約 ~2 GiB），支援向上選擇 64 / 96 / 128 GiB 並具**單調不縮小保護**。
- **客體 vs 宿主容量分列**：介面與 CLI 明確區分「Android 來賓 `/data` 總量與可用空間（來自實際 `df -k /data`）」與「macOS 宿主磁碟剩餘空間（`statvfs`）及該 AVD 宿主 sparse 實占」。
- **已加密 Play 舊機 vs 明文 ext4 離線擴容邊界（誠實揭露）**：
  - 經實機查證，`android-37.0` `google_apis_playstore` 映像啟用 `EncryptUserData=on` 與 `dm-default-key` metadata 加密（`vendor.img` `fstab` 掛載 `/data` 為 `keydirectory=/metadata/vold/metadata_encryption` 且無 `resize` 旗標，且 `user` build 無 `adb root`），**已首次開機的加密 Google Play 舊機無法在 macOS 宿主上安全離線原地擴容**。
  - `--expand-storage <GiB>` 與介面「離線無損擴容」會先檢查實際 ext4 superblock 魔數（`0xEF53`）：僅對未開機或未加密明文 ext4 執行 `OperationMutexGuard` + 宿主空間預檢 + 原子備份 + `qemu-img`/`e2fsck`/`resize2fs` 無損擴容（失敗自動逐位元組還原）；對已加密 Play 舊機則**誠實回傳 `ENCRYPTED_USERDATA_OFFLINE_RESIZE_UNSUPPORTED` 並原封保留舊機（絕不假擴容、絕不 wipe）**。
  - **並存另建 64 GiB+ 新機（絕不稱作無損擴容、絕不自動替換原機）**：介面與 CLI（`--create-instance <id> --disk-gib 64`、`--list-instances`）明確告知「**另建的 64 GiB 新受管裝置不會繼承原機的已安裝 App、Google 登入與遊戲存檔**」，完整保留原受管裝置供使用者隨時切回。

### 2.2 桌面／平板大螢幕設定（`sw720dp >= 600dp`、可回復遷移與活機重連防誤報）
- 預設採 `1920 × 1080 @ 240 DPI`（`sw720dp`、`SCREENLAYOUT_SIZE_XLARGE`）、`hw.initialOrientation=landscape`、`hw.device.name=tablet`、`skin.path=_no_skin`、`showDeviceFrame=no` 與 `-no-skin` 啟動參數。
- **可回復遷移（不 wipe `userdata`、不自動重設使用者自訂顯示覆寫）**：`--apply-tablet-profile` / `--revert-tablet-profile` 完整備份原 `profile.ini` 與 `config.ini`，絕不更動 `userdata-qemu.img*`，且預設不自動清除既有的 `wm size`/`wm density` 自訂覆寫（僅於明確指定 `--clear-wm-overrides` 時於下次冷開重設）。
- **活機重連防誤報**：重連執行中裝置時比對實測 `wm size` / `wm density` / `am get-config` 與已保存設定；若不同則明確標示 `hardware_changes_pending_restart=true`（不誤報新設定已生效）。
- **系統映像特性誠實註記**：官方 `android-37.0` `google_apis_playstore`（`sdk_gphone64_arm64`）雖可在 `sw>=600dp` 呈現橫向大螢幕與 `xlarge` 配置，但特定內建 App（如系統「設定」雙欄或未登入 Google Play 畫面）與外部 Qt 模擬器視窗工具列仍受官方映像與 Qt 宿主視窗架構限制，實際表現詳見 [docs/dmg-play-bootstrap-prototype.md](docs/dmg-play-bootstrap-prototype.md)。

### 2.3 Mac 內建注音（繁體中文）輸入橋接（過渡狀態 Transitional）
- **架構與隱私紅線**：所有注音組字（`preedit`）完全留在 macOS 本機；絕不使用 `adb shell input text`（僅 ASCII）、絕不使用 gRPC `sendKey`（丟棄非 ASCII）、**零剪貼簿**、**零全域鍵盤監聽**、**零輸入文字日誌**。
- 僅將選字確定後的 UTF-8（Base64 編碼）或退格指令送往四維驗證之受管 Android 內**原創 MIT `MandroiImeService`**（`android-ime/`，以 `android.permission.DUMP` 保護、呼叫 `InputConnection.commitText` / `deleteSurroundingText`）。
- **誠實標示過渡狀態**：因外部 Android Emulator Qt 視窗目前未內嵌於 MandroiPlayer 視窗且不直接接收 macOS 注音組字，本階段 GUI 提供「**App 內 Mac 注音輸入橋接列（過渡狀態 Transitional）**」，尚非於外部模擬器畫面直接收音。

## 3. 最小建置與測試指令

```sh
# 1. 編譯檢查與離線單元／回歸測試（含首次準備、64 GiB 儲存、平板遷移與活機防誤報、雙欄注音 IME 狀態機）
cargo check --locked --offline
cargo test --locked --offline

# 2. 離線核對啟動器第三方開源聲明與 Cargo.lock／固定上游來源清單一致性
python3 scripts/generate_third_party_notices.py --check
python3 scripts/generate_third_party_notices.py --test

# 3. 建置公開候選輕量 DMG（不含 Android SDK／系統映像）
./scripts/build_dmg.sh

# 4. （僅本機自用，嚴禁上傳 GitHub）建置單檔離線完整 DMG
./scripts/build_standalone_dmg.sh

# 5. （選用）編譯原創 MIT Android InputMethodService APK（輸出至 gitignored dist/mandroi-ime.apk）
./scripts/build_ime_apk.sh

# 6. 執行驗證器自檢（含公開版與離線獨立版零執行防線）
python3 scripts/verify_dmg_bundle.py --test

# 7. 嚴格兩階段驗證公開候選 DMG 與本機離線獨立 DMG
python3 scripts/verify_dmg_bundle.py \
  --dmg dist/MandroiPlayer.dmg \
  --manifest dist/build-manifest.json \
  --expected-commit "$(git rev-parse HEAD)" \
  --require-license \
  --check-missing-runtime-gui

python3 scripts/verify_dmg_bundle.py \
  --dmg dist/MandroiPlayer-Standalone.dmg \
  --manifest dist/standalone-build-manifest.json \
  --expected-commit "$(git rev-parse HEAD)" \
  --require-license

# 8. 驗證 Cargo metadata 之 SPDX 授權欄位
cargo metadata --no-deps --format-version 1
```

## 4. 授權與第三方邊界

- **自有原始碼授權**：本專案自有原始碼（含 Rust 啟動器與 `android-ime/` 原創 Android `InputMethodService`）採 **MIT License**，完整條文見 [LICENSE](LICENSE)（並隨附於 `MandroiPlayer.app/Contents/Resources/LICENSE`）。
- **啟動器第三方開源聲明**：[third_party/THIRD_PARTY_NOTICES.md](third_party/THIRD_PARTY_NOTICES.md) 與 [third_party/inventory.json](third_party/inventory.json)（對應 [scripts/third_party_pinned_sources.json](scripts/third_party_pinned_sources.json)，打包為 `Contents/Resources/third_party/` 共 103 檔）涵蓋 116 個鎖定一般依賴套件、7 項內嵌資源及 Rust 工具鏈聲明；上游 8 筆授權原文缺口誠實列為公開發布阻塞項。
- **第三方元件授權邊界**：**MIT 僅適用於 MandroiPlayer 自有原始碼**，絕不適用於亦不涵蓋 Android SDK / Emulator / ADB、Android 系統映像、Google Play 商店（`com.android.vending`）或 Google Play 服務（`com.google.android.gms` / GMS）。

## 5. 相關文件

- [docs/dmg-play-bootstrap-prototype.md](docs/dmg-play-bootstrap-prototype.md)：雙產物架構、使用者同意首次準備流程、64 GiB 儲存實測結論、平板大螢幕驗證邊界與注音 IME 橋接說明。
