# MandroiPlayer 雙產物架構、首次準備流程、64 GiB 儲存、大螢幕與 Mac 注音 IME 技術說明

> **性質聲明**：本文件涵蓋 (1) **GitHub 公開交付候選輕量 DMG（`dist/MandroiPlayer.dmg`）** 與 (2) **本機單檔離線自用完整 DMG（`dist/MandroiPlayer-Standalone.dmg`，嚴禁上傳 GitHub）** 之設計、實作與邊界。**本階段仍非 P0 放行，亦未發布正式 GitHub Release。**

---

## 1. 雙產物架構與合規隔離

1. **GitHub 公開交付候選輕量 DMG（`scripts/build_dmg.sh` → `dist/MandroiPlayer.dmg`）**：
   - 僅含 MandroiPlayer 自有 MIT 執行檔、`LICENSE` 與 103 份啟動器第三方開源聲明（`Contents/Resources/third_party/`），**零內含 Android SDK、Emulator、系統映像或 GMS**。
   - **App 內建使用者同意之首次準備流程（`src/setup.rs`）**：
     - 強制條款同意閘門（`user_accepted_terms: bool`，GUI 核取方塊預設未勾選，未勾選時零網路請求、零檔案寫入；絕不代勾選或自動同意條款）。
     - 明確揭露 Google 官方條款（`android-sdk-license`、`android-sdk-arm-dbt-license`、`https://developer.android.com/studio/terms`），由使用者自行閱讀同意後直接從 Google 官方 Android SDK Repository XML 解析並下載 `platform-tools`、`emulator`（macOS `arm64`）與 ARM64 `google_apis_playstore` 系統映像。
     - 逐檔驗證位元組長度與 RFC 3174 SHA-1 雜湊，並於解壓前以純 Rust ZIP Central Directory 安全稽核拒絕任何 Zip Slip（`..`／絕對路徑／反斜線）與 Unix 符號連結，解壓後再次遞迴稽核並安裝至受管可寫 `<data_root>/runtime/`（不寫入 `.app`，不觸碰 `~/.android`）。
2. **本機單檔離線自用完整 DMG（`scripts/build_standalone_dmg.sh` → `dist/MandroiPlayer-Standalone.dmg`）**：
   - 僅供單一 Apple Silicon Mac 本機離線自用，**嚴禁上傳 GitHub 或對外散佈**。
   - 打包乾淨 `Contents/Resources/runtime/`（`platform-tools`、完整保留 Google 簽章與 `com.apple.security.hypervisor` 權限之 `emulator`、單一 ARM64 `google_apis_playstore` 系統映像與 `.standalone-runtime` 標記），透過外層獨立 Ad-hoc 簽章（不使用 `--deep`）維持 `codesign --verify --deep --strict` 與 `qemu-system-aarch64` hypervisor 權限完整。
   - 執行期由 `Info.plist` `MandroiPlayerRuntimeMode=bundled-standalone` 鎖定**嚴格不回退外部 SDK**（缺件即回報 `MISSING_BUNDLED_RUNTIME`），且強制唯讀 `.app` 與可寫資料目錄（`ANDROID_USER_HOME` / `ANDROID_EMULATOR_HOME` / `ANDROID_AVD_HOME`）分離，預設使用非 5037 專屬 loopback ADB 埠（`5047`）。

---

## 2. 64 GiB 儲存空間實測結論與設計（`src/storage.rs`）

- **新機預設 64 GiB sparse**：新建受管隔離裝置預設 `disk.dataPartition.size=64G`（qcow2 按需增長，首次冷開後 Android `/data` 可用約 ~62 GiB，宿主實體占用約 ~2 GiB），具單調不縮小保護。
- **客體與宿主容量明確分列**：GUI 與 CLI 均分別回報 Android 來賓 `df -k /data` 容量與 macOS 宿主 `statvfs` 剩餘空間及該 AVD sparse 實際占用。
- **已加密 Google Play 舊機無法原地無損擴容之實證結論**：
  - 實地檢查 `android-37.0` `google_apis_playstore` `vendor.img` 內 `fstab` 為 `/dev/block/vdc /data ext4 ... keydirectory=/metadata/vold/metadata_encryption,latemount`（啟用 `EncryptUserData=on` / `dm-default-key`），無 `resize` 旗標且 `user` build 無 `adb root`。
  - 首次開機後 `userdata-qemu.img.qcow2` 區塊層全為密文（無明文 ext4 superblock `0xEF53`），即使將底層與 overlay 雙層虛擬大小皆擴至 64 GiB，重開後客體 `/data` 仍停在原容量。
  - 因此 `--expand-storage <GiB>` 會實測驗證 superblock：僅對未開機或未加密明文 ext4 執行原子備份 + `qemu-img`/`e2fsck`/`resize2fs` 無損擴容（失敗自動逐位元組還原）；對已加密 Play 舊機誠實拒絕（`ENCRYPTED_USERDATA_OFFLINE_RESIZE_UNSUPPORTED`）且原封保留舊機，並提供**並存另建 64 GiB+ 新受管隔離裝置（保留原機供隨時切回、明確告知不繼承原機 App／Google 登入／遊戲存檔，絕不稱為無損擴容）**。

---

## 3. 桌面／平板大螢幕設定與系統映像邊界（`src/instance.rs`、`src/lifecycle.rs`）

- 預設新機採 `1920 × 1080 @ 240 DPI`（`sw720dp >= 600dp`、`SCREENLAYOUT_SIZE_XLARGE`）、`hw.device.name=tablet`、`hw.initialOrientation=landscape`、`skin.path=_no_skin`、`showDeviceFrame=no` 與 `-no-skin`。
- 提供可回復遷移（`--apply-tablet-profile` / `--revert-tablet-profile`）：備份遷移前 `profile.ini` 與 `config.ini`，絕不 wipe `userdata-qemu.img*`，且預設**不自動清除既有的自訂 `wm size` / `wm density` 覆寫**（須明確傳入 `--clear-wm-overrides` 才於下次冷開清除）。
- **活機重連防誤報**：重連已運行中 VM 時，比對實測顯示參數與已保存 profile，若有差異即設 `hardware_changes_pending_restart=true`（絕不誤報新硬體設定已套用）。
- **系統映像與視窗實況**：官方 `android-37.0` `google_apis_playstore`（`sdk_gphone64_arm64`）在 `sw720dp` 下呈現 `xlarge` 橫向配置，但部分系統內建畫面（如未登入 Google Play 或特定系統設定雙欄條件）與外部 Qt 模擬器工具列仍受官方映像與外部 Emulator 視窗本身限制，須以實測畫面與系統屬性為準。

---

## 4. Mac 內建注音（繁體中文）輸入橋接（`src/ime.rs`、`android-ime/`）

- **過渡狀態聲明（Transitional）**：因外部 Android Emulator Qt 視窗不直接接收 macOS 注音 IME 組字事件，本版本於 MandroiPlayer 內提供「Mac 注音輸入橋接列（過渡狀態）」，尚未於外部模擬器畫面直接收音。
- **狀態機與原創 MIT Android IME**：
  - `src/ime.rs` 以 `ImeSessionStateMachine` 將注音組字（`preedit`）完全留在 macOS，支援組字內退格、Esc 取消、切換欄位與視窗失焦自動捨棄殘留組字（絕不殘送至任一欄位），完整通過雙欄焦點測試序列。
  - `android-ime/` 為 MandroiPlayer 原創 MIT 最小 `InputMethodService`（`MandroiImeService`，由 `scripts/build_ime_apk.sh` 編譯為本機 gitignored `dist/mandroi-ime.apk`），以 `android.permission.DUMP` 保護廣播通道並透過 `InputConnection.commitText` / `deleteSurroundingText` 直接送入焦點文字欄。
  - **嚴格紅線**：絕不使用 `adb shell input text`、絕不使用 gRPC `sendKey`、零剪貼簿、零全域鍵盤監聽、零輸入內容日誌。

---

## 5. 公開發布前仍待解除之阻塞項

1. 消費性免費離線重散佈含 Google Play / GMS 系統映像的公開授權仍未通過（P0 未放行）。
2. Apple Developer ID 簽章（`.app` 與 `.dmg`）及 Apple Notarization / ticket stapling 尚未於本機建置流程執行。
3. 上游 Rust 鎖定套件之 8 筆授權原文缺口（`dispatch 0.2.0` 及 7 個 `objc2` 系列套件）尚未於依賴層解決。
