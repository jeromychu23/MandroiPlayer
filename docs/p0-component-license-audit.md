# P0 元件清單、授權查核與離線交付可行性報告

> **階段**：P0（元件組合與授權可行性閘門）  
> **對照章節**：專案執行計畫「里程碑與停止條件 — P0」及「先決條件與候選方案」  
> **查核日期**：2026-12-22  
> **目標平台**：macOS Apple Silicon（`arm64` / `aarch64`）

---

## 1. 閘門結論（P0 Gate Verdict）

- **查核結果**：**無完整合格組合（P0 未通過，觸發停止條件）**。
- **處置方式**：依 P0 停止條件保留既有 Rust 原型（`src/main.rs`、`src/engine.rs`，既有單元測試維持全數通過），**不進入 P1**；不自行抽取 GMS、不重包第三方 App、不以事後連網下載或修改需求替代通過條件。
- **核心結構性阻塞**：
  1. **開源基礎層（Hypervisor / Emulator / QEMU / AOSP / ADB）**本身多採 Apache-2.0、GPLv2、LGPL-2.1 或 MIT 授權，可於遵守各自授權義務（保留 `NOTICE`、GPL/LGPL 原始碼提供義務等）的前提下合法離線內含。
  2. **專有服務層（Google Play 商店 `com.android.vending` 與 Google Play 服務 `com.google.android.gms`，合稱 GMS）**不屬於 AOSP，僅能透過與 Google 簽署 OEM 專屬授權（MADA，且需通過 CTS/GTS 相容性認證）取得預載與再散佈權。
  3. 目前 Apple Silicon macOS 上**不存在**任何已證實同時符合以下全部條件的公開免費組合：(a) 允許免費日常個人遊玩、(b) 合法將引擎、ARM64 系統映像、官方 Google Play 商店與 Play Services 及 ADB 打包為單一離線安裝檔、(c) 首次安裝與開機不強制連網啟用或額外下載、(d) 提供公開介面控制啟停與 ADB。

---

## 2. 評估狀態定義與核心授權分界

### 2.1 評估狀態標籤

| 狀態 | 定義 |
| --- | --- |
| **已證實** | 已由官方條款、官方儲存庫清單（XML manifest）或官方技術文件明確支持且符合該項條件。 |
| **明確不符** | 官方條款、授權範圍、技術架構或平台支援已明確禁止、排除或不滿足該項條件。 |
| **缺證** | 供應者未公開足夠的官方文件、條款明文或發佈雜湊以證明符合該項條件；在取得可核對證據前視為未通過。 |

### 2.2 開源元件個別授權 vs. Google Play 商店與 GMS（強制區分）

| 層級 | 代表元件 | 授權性質與官方依據 | 對離線打包與日常遊玩之影響 |
| --- | --- | --- | --- |
| **開源元件層** | AOSP 核心系統（不含 GMS）、`adb` 原始碼、Android Emulator（QEMU / gfxstream 原始碼）、QEMU、Cuttlefish、支援函式庫（如 `glib-2.0`） | 主要採 Apache-2.0（AOSP / `adb` / Emulator 部分程式碼）、GPLv2（Linux kernel / QEMU 核心）、LGPL-2.1（部分函式庫如 `glib-2.0`）、MIT（Cuttlefish 部分工具）。Google Android SDK License Agreement **§3.5** 明文規定：受開源授權涵蓋之 SDK 元件，其使用、複製與散佈僅受該開源授權條款拘束（而非 SDK 專有條款）。官方來源：[AOSP Licenses](https://source.android.com/docs/setup/contribute/licenses)、[Android SDK Terms](https://developer.android.com/studio/terms)、[QEMU License](https://www.qemu.org/license/)。 | 遵守開源義務（保留著作權聲明、`NOTICE`、GPLv2/LGPL-2.1 對應原始碼與動態連結／重連結要求）即可免費使用及離線打包；但**不含 Google Play 商店與 Google Play 服務**。 |
| **專有 GMS 層** | Google Play 商店（`com.android.vending`）、Google Play 服務（`com.google.android.gms`）及內含 GMS 之 `google_apis_playstore` 系統映像 | 專有閉源軟體，由 Google 保留一切權利。[Google Mobile Services 官方頁面](https://www.android.com/gms/)明文指出：「*GMS is not part of AOSP. GMS is only available through a licence with Google*」。透過 Android SDK 發布之 `google_apis_playstore` ARM64 映像受 `android-sdk-arm-dbt-license` 拘束（含 **§1.1、§3.1、§3.4、§4.7**），**不適用 §3.5 開源豁免**。 | **§3.1** 限於開發 Android 應用程式（不含日常消費性遊玩）；**§3.4** 明確禁止複製（備份除外）、修改或再散佈 SDK 任何專有部分；**§4.7** 另載明僅限應用程式開發與除錯用途。無 OEM MADA 授權即無法合法內含 GMS 離線打包。 |

---

## 3. 候選方案與逐元件授權查核表

> **雜湊說明**：下表僅列出**官方發佈清單或官方下載頁公開之雜湊值**並標註對應的官方發佈檔名；若供應者未公開雜湊值，誠實標示為 **缺證**。

### 3.1 候選 A：Google Android SDK（Android Emulator + ARM64 Google Play 系統映像 + Platform-Tools / ADB + Command-line Tools）

#### 候選 A 總評：**明確不符（觸發 P0 阻塞）**
- 開源工具層在遵守個別開源授權下具備技術可行性，但 Google Play 系統映像與內含之 GMS（Play 商店／Play Services）受 `android-sdk-arm-dbt-license`（§§1.1、3.1、3.4、4.7）與 Google 專有 GMS 條款限制，**明確不符**「免費日常遊玩」與「單包離線內含」兩項必要條件。

| 元件 | 版本 | 供應者與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款與官方連結 | 費用與義務 | 免費日常遊玩 | 單包離線內含（重散佈／打包） | 強制首次連網啟用 | 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **引擎：Android Emulator（macOS arm64）** | `37.3.10`（BuildId `16970787`，stable） | Google LLC；清單：[repository2-3.xml](https://dl.google.com/android/repository/repository2-3.xml)；封包：`https://dl.google.com/android/repository/emulator-darwin_aarch64-16970787.zip`；原始碼：[external/qemu](https://android.googlesource.com/platform/external/qemu/) | `SHA-1: 3ec739595d44092e835f006d806dd380bc8d6dd7`（對象：官方封包 `emulator-darwin_aarch64-16970787.zip`，`420,629,851` bytes） | 預編譯 SDK 封包掛載 `android-sdk-license`（[Android SDK Terms](https://developer.android.com/studio/terms)）；依 **§3.5**，其開源部分受個別開源授權拘束（含 Apache-2.0、GPLv2、LGPL-2.1 如 `glib-2.0`、BSD，詳見封包內 `NOTICE.txt`） | 免費；若採開源層散佈須履行 Apache-2.0 `NOTICE`、GPLv2/LGPL-2.1 原始碼提供與授權聲明義務；若直接轉發未拆分專有部分之 SDK 封包仍受 §3.4 拘束 | **缺證**（官方預編譯 SDK 封包受 §3.1 限開發用途；若完全自開源原始碼建置並分離專有元件，開源授權本身不限個人使用） | **缺證**（依 §3.5 須逐一剝離專有二進位並履行 GPLv2/LGPL-2.1 原始碼義務，不可直接重包 SDK 專有部分） | **已證實**（不強制首次連網；離線可啟動既有 AVD） | **已證實**（官方 CLI `emulator -avd ...`、`-no-window`、`adb emu kill`，見[Emulator CLI 文件](https://developer.android.com/studio/run/emulator-commandline)） |
| **ADB：Android SDK Platform-Tools（macOS）** | `37.0.3`（stable） | Google LLC；清單：[repository2-3.xml](https://dl.google.com/android/repository/repository2-3.xml)；封包：`https://dl.google.com/android/repository/platform-tools_r37.0.3-darwin.zip`；原始碼：[packages/modules/adb](https://android.googlesource.com/platform/packages/modules/adb/) | `SHA-1: d48920e2650321710b4d15d3acd9e277d59cd55b`（對象：官方封包 `platform-tools_r37.0.3-darwin.zip`，`16,597,626` bytes） | 預編譯封包掛載 `android-sdk-license`（[Android SDK Terms](https://developer.android.com/studio/terms)）；依 **§3.5**，AOSP `adb` 開源元件採 Apache-2.0（見封包內 `NOTICE.txt` 與 [AOSP Licenses](https://source.android.com/docs/setup/contribute/licenses)） | 免費；Apache-2.0 要求保留著作權聲明、授權全文與 `NOTICE` | **已證實**（AOSP Apache-2.0 授權不限制個人非商業使用） | **已證實**（針對 Apache-2.0 開源 `adb` 元件並保留 `NOTICE`；不含任何專有 SDK 元件） | **已證實**（不強制連網） | **已證實**（官方 ADB 協定與 CLI，見[ADB 官方文件](https://developer.android.com/tools/adb)） |
| **輔助工具：Command-line Tools（`sdkmanager` / `avdmanager`）** | `24.0`（macOS arm64） | Google LLC；清單：[repository2-3.xml](https://dl.google.com/android/repository/repository2-3.xml)；封包：`https://dl.google.com/android/repository/commandlinetools-mac_arm64-17093898_latest.zip` | `SHA-1: 5b48dd166df0f8c1fd468a2420f1b763df069a9c`（對象：官方封包 `commandlinetools-mac_arm64-17093898_latest.zip`，`148,818,148` bytes） | `android-sdk-license`（[Android SDK Terms](https://developer.android.com/studio/terms)）；開源模組依 §3.5 受 Apache-2.0 等開源授權拘束 | 免費；受 SDK 條款與對應開源 `NOTICE` 拘束；`sdkmanager` 本身需連網拉取套件，不適用完全離線首次下載 | **明確不符**（SDK 條款 §3.1 限於應用程式開發） | **明確不符**（SDK 條款 §3.4 禁止未經授權複製／再散佈 SDK 套件；且離線單包不應仰賴 `sdkmanager` 執行期下載） | **明確不符**（`sdkmanager` 下載映像需連網；`avdmanager` 可離線建立既有映像之 AVD） | **已證實**（公開 CLI 建立與管理 AVD，見[AVD 文件](https://developer.android.com/studio/run/managing-avds)） |
| **ARM64 系統映像（Google Play，API 35 — 對應原型 `DEFAULT_IMAGE`）** | API `35` rev `9`（`system-images;android-35;google_apis_playstore;arm64-v8a`） | Google LLC；清單：[google_apis_playstore/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml)；封包：`https://dl.google.com/android/repository/sys-img/google_apis_playstore/arm64-v8a-35_r09.zip` | `SHA-1: b01416bc0bca12a85295dad179f9b8a1cae3d1e6`（對象：官方映像封包 `arm64-v8a-35_r09.zip`，`1,789,211,399` bytes） | `android-sdk-arm-dbt-license`（見官方 `sys-img2-3.xml` 內文與 [Android SDK Terms](https://developer.android.com/studio/terms)）：含 **§1.1、§3.1、§3.4、§3.5、§4.7** | 免費但附嚴格用途與散佈限制：§3.1 僅限開發相容 Android 應用；§3.4 禁止複製（備份外）、修改與再散佈；§4.7 載明僅限應用開發與除錯；須保留所有權利聲明（§3.8） | **明確不符**（§3.1 限開發用途，§4.7 重申僅供應用開發與除錯，未授權日常遊玩） | **明確不符**（§3.4 明文禁止複製與再散佈；映像內含專有 GMS，不適用 §3.5 開源豁免） | **已證實**（映像本身下載後可離線冷開機進入桌面；商店登入除外） | **已證實**（配合 Emulator CLI 與 ADB 運作） |
| **ARM64 系統映像（Google Play，API 37.0 / 37.2）** | API `37.0` rev `8`；API `37.2` rev `8`（最新穩定版） | Google LLC；清單：[google_apis_playstore/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml)；封包：`arm64-v8a-37.0_r08.zip` / `arm64-v8a-37.2_r08.zip` | `SHA-1: ac251e27178d78cffb0b7ee577d79643491a89a6`（對象：`arm64-v8a-37.0_r08.zip`，`2,166,618,231` bytes）；`SHA-1: b8a193f175c25f0bd2041380a23999ca66c182b5`（對象：`arm64-v8a-37.2_r08.zip`，`2,326,003,186` bytes） | `android-sdk-arm-dbt-license`（同上 §§1.1、3.1、3.4、3.5、4.7） | 同上（免費但僅限開發與除錯，禁止再散佈） | **明確不符**（同上 §3.1 與 §4.7） | **明確不符**（同上 §3.4） | **已證實**（映像本身可離線冷開機） | **已證實**（配合 Emulator CLI 與 ADB 運作） |
| **Google Play 商店（`com.android.vending`）與 Google Play Services（`com.google.android.gms`）** | 隨上述 `google_apis_playstore` 映像內建（無獨立官方下載封包） | Google LLC；官方說明：[Android GMS](https://www.android.com/gms/)、[Managing AVDs](https://developer.android.com/studio/run/managing-avds) | **缺證**（無獨立公開封包與獨立官方雜湊；以專有 APK 形式封裝於受限系統映像 `system.img` 內） | Google 專有授權／GMS 授權（非 AOSP 開源）；於 SDK 映像內受 `android-sdk-arm-dbt-license` §§1.1、3.1、3.4 拘束，商業預載須另簽 OEM MADA | 個人不可取得公開免費再散佈授權；嚴禁獨立抽取或重包 | **明確不符**（SDK 內附 GMS 僅限開發測試，無授權個人打包作日常消費遊玩） | **明確不符**（非開源元件，不適用 §3.5；§3.4 禁止再散佈，且無公開 MADA） | **已證實**（套件本身可隨映像離線開機呈現，但實際登入與下載 App 需連網） | **已證實**（可由 `adb shell pm` / `monkey` 查驗與喚起） |

---

### 3.2 候選 B：開源虛擬化元件（QEMU / Cuttlefish / Apple Virtualization.framework）+ AOSP ARM64 + AOSP ADB

#### 候選 B 總評：**明確不符（缺少合法 Google Play / GMS 來源，觸發 P0 阻塞）**
- 虛擬化引擎、AOSP 作業系統核心與 ADB 具備完整的開源授權路徑；但 **AOSP 不包含 Google Play 商店與 Google Play Services**，且在未取得 Google 正式 GMS 授權前無法合法納入，依停止條件亦嚴禁自行抽取 GMS 或以非官方套件替代。

| 元件 | 版本 | 供應者與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款與官方連結 | 費用與義務 | 免費日常遊玩 | 單包離線內含（重散佈／打包） | 強制首次連網啟用 | 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **引擎選項 B1：QEMU（含 Apple HVF 支援）** | `11.2.0`（官方最新穩定原始碼發佈） | QEMU Project；來源：[qemu.org/download](https://www.qemu.org/download/)、`https://download.qemu.org/qemu-11.2.0.tar.xz` | **缺證**（官方未發佈 `SHA256SUMS`，改以 PGP 簽章檔 `https://download.qemu.org/qemu-11.2.0.tar.xz.sig` 驗證 `qemu-11.2.0.tar.xz`） | GPLv2 為主，部分模組採 LGPL-2.1 / BSD / MIT（[QEMU License](https://www.qemu.org/license/)） | 免費；若散佈二進位，須遵守 GPLv2 / LGPL-2.1 對應原始碼提供義務與授權宣告 | **已證實**（GPLv2 / LGPL-2.1 不限制個人使用用途） | **已證實**（遵守 GPLv2 / LGPL-2.1 原始碼義務下允許離線內含與散佈） | **已證實**（完全離線運作） | **已證實**（完整 CLI / QMP 公開控制介面） |
| **引擎選項 B2：Android Cuttlefish（含 macOS 移植社群分支）** | `main`（來源持續演進，無統一 macOS arm64 預編譯發佈版） | Google / AOSP（主線）：[Cuttlefish Docs](https://source.android.com/docs/devices/cuttlefish)、[google/android-cuttlefish](https://github.com/google/android-cuttlefish) | **缺證**（官方未提供 macOS arm64 獨立預編譯封包與對應雜湊） | Apache-2.0（AOSP 主體）與 MIT（部分 host installer 工具，見 `LICENSE`） | 免費；須保留著作權聲明、授權條文與 `NOTICE`；macOS 支援仰賴額外 QEMU / 移植維護 | **已證實**（Apache-2.0 / MIT 不限制個人使用） | **已證實**（開源授權允許離線內含，唯需自行維護 macOS 建置） | **已證實**（不強制連網） | **已證實**（官方 `launch_cvd` / `stop_cvd` 與 ADB 支援） |
| **引擎選項 B3：Apple Virtualization.framework** | 隨宿主 macOS 版本提供 | Apple Inc.；來源：[Apple Developer Documentation](https://developer.apple.com/documentation/virtualization) | **不適用**（為 macOS 系統內建框架，無獨立散佈檔案或雜湊） | Apple macOS / Xcode SDK License（使用 `com.apple.security.virtualization` entitlement 需符合 macOS 簽章要求） | 框架免費；若需簽章／公證散佈涉及 Apple Developer Program 規定，且需另行提供 guest Android 核心與驅動 | **已證實**（宿主系統內建框架可供本機執行） | **已證實**（由宿主 macOS 原生提供，無需重包框架本體） | **已證實**（完全離線可用） | **已證實**（公開 Swift / Obj-C API；可自行實作啟停與 vsock/ADB 橋接） |
| **ARM64 系統映像：AOSP（純開源，不含 GMS）** | 自行建置 AOSP 或參考官方純 AOSP 預編譯映像 `android-35;default;arm64-v8a` rev `2` | AOSP：[source.android.com](https://source.android.com/docs/setup/contribute/licenses)；官方預編譯清單：[sys-img/android/sys-img2-3.xml](https://dl.google.com/android/repository/sys-img/android/sys-img2-3.xml) | 自建 AOSP 依建置產物計算；Google 預編譯檔 `SHA-1: 2026a06409db630b56711afdbffb457c1dbaed49`（對象：`arm64-v8a-35_r02.zip`，`769,099,654` bytes） | 自建 AOSP：Apache-2.0（使用者空間）+ GPLv2（Linux kernel）。註：直接取用 Google 預編譯封包仍掛載 `android-sdk-license` | 免費；自建 AOSP 須履行 Apache-2.0 `NOTICE` 與 Linux kernel GPLv2 原始碼義務 | **已證實**（僅限自建純 AOSP；預編譯 SDK 封包則受 §3.1 限制） | **已證實**（僅限自建純 AOSP 並履行開源義務） | **已證實**（完全離線開機進 AOSP 桌面） | **已證實**（標準 `adbd` 支援） |
| **ADB：AOSP `adb`（自開源建置）** | 對應 AOSP 主線版本 | AOSP：[packages/modules/adb](https://android.googlesource.com/platform/packages/modules/adb/) | 依建置版本與編譯產物產生（無單一固定跨版本雜湊） | Apache-2.0（[AOSP Licenses](https://source.android.com/docs/setup/contribute/licenses)） | 免費；保留授權與 `NOTICE` | **已證實** | **已證實** | **已證實** | **已證實** |
| **Google Play 商店與 Google Play Services（GMS）** | **無合法開源版本** | Google LLC；官方說明：[Android GMS](https://www.android.com/gms/) | **無**（非開源，無合法公開可內含封包） | 專有閉源；僅透過與 Google 簽署 OEM MADA 取得 | 無法透過公開開源管道取得免費合法授權；嚴禁自行抽取 GMS 或以非官方替代品規避 | **明確不符**（AOSP 不含 GMS，且無合法授權來源） | **明確不符**（無 GMS 合法再散佈權） | **明確不符**（元件本身即不存在合法來源） | **不適用**（缺少元件本體） |

---

### 3.3 候選 C：BlueStacks Air / BlueStacks Desktop（macOS）

#### 候選 C 總評：**明確不符（觸發 P0 阻塞）**
- 屬專有閉源商業產品，服務條款明確禁止複製、修改、再散佈或重包，且官方未提供授權第三方離線打包之 runtime、未公開官方校驗雜湊、Air 與 Desktop 兩套產品線之功能與 ADB 支援亦不可混用。

| 元件 | 版本 | 供應者與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款與官方連結 | 費用與義務 | 免費日常遊玩 | 單包離線內含（重散佈／打包） | 強制首次連網啟用 | 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **整合套件（引擎 + Android 映像 + Google Play 商店／Services + 支援函式庫）** | 滾動發佈（官網動態下載，未固定公開獨立元件版本表） | now.gg, Inc. (BlueStacks)；官方說明：[BlueStacks Air on Mac](https://support.bluestacks.com/hc/en-us/articles/32272892398093-How-to-install-and-play-games-with-BlueStacks-Air-on-Mac)、[BlueStacks Desktop on Mac](https://support.bluestacks.com/hc/en-us/articles/50334359047949-BlueStacks-Desktop-on-Mac) | **缺證**（官方未於公開下載頁或支援文件提供單獨驗證之 SHA-256 / SHA-1 雜湊清單） | [BlueStacks Terms of Use](https://www.bluestacks.com/terms-and-privacy.html)：明文禁止未經事前同意複製、重製、修改、散佈、授權或逆向工程任何非屬使用者自有之服務與軟體內容 | 個人使用免費（含商業營運／廣告模式）；禁止重包、轉散佈、修改或作為第三方產品內嵌元件 | **已證實**（針對使用者自行安裝官方原版 BlueStacks App 進行個人遊玩；但不授權由第三方重包發佈） | **明確不符**（Terms of Use 明文禁止 `copy, reproduce, modify... distribute, license`；不可納入自製單一離線安裝包） | **缺證**（標準安裝／首次設定流程多需連網下載元件或初始化，無官方保證完全離線冷開機之規格） | **缺證**（Desktop 官方文件記載可啟用 ADB，但 Air 與 Desktop 屬不同產品路徑且皆無公開官方 CLI 供第三方管理器控制 VM 生命週期） |

---

### 3.4 候選 D：Genymotion Desktop（macOS Apple Silicon）

#### 候選 D 總評：**明確不符（觸發 P0 阻塞）**
- 雖具備官方 macOS 下載包與公開 SHA-256、個人免費方案及 `gmtool` CLI，但在**三項核心必要條件均明確不符**：(1) 禁止再散佈／離線打包、(2) 強制連網登入帳號且離線授權權杖僅維持 15 天、(3) 因智慧財產權原因**預設不含 Google Play / GMS**（仰賴啟動後另行下載安裝非官方 Open GApps）。

| 元件 | 版本 | 供應者與官方來源 URL | 官方雜湊（Hash）與對應對象 | 適用條款與官方連結 | 費用與義務 | 免費日常遊玩 | 單包離線內含（重散佈／打包） | 強制首次連網啟用 | 公開啟停（CLI）與 ADB 能力 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **引擎與管理器：Genymotion Desktop（macOS）** | `3.12.0` | Genymobile SAS；下載頁：[Genymotion Download](https://www.genymotion.com/product-desktop/download/)；封包：`https://dl.genymotion.com/releases/genymotion-3.12.0/genymotion-3.12.0.dmg` | `SHA-256: 994c24a56cd66dfd78e142a16f26cabf600c30efe831fd7f1415d78c9977cd42`（對象：官方 macOS 安裝映像 `genymotion-3.12.0.dmg`） | [Genymotion Terms and Conditions](https://www.genymotion.com/legal-terms-and-conditions/)；[License Guide](https://docs.genymotion.com/usage/desktop/license_registration/) | Personal Use 免費（僅限非商業個人用途）；專有授權保留所有未明示授予之權利，禁止複製、逆向工程、轉授權或未經書面同意再散佈 | **缺證**（Personal Use 允許個人非商業使用，但條款保留隨時終止或變更免費方案之權利，且不包含商業／第三方重包情境） | **明確不符**（Terms 禁止未經書面許可複製、轉讓或再散佈軟體，且虛擬裝置映像需透過帳號下載） | **明確不符**（官方 [License Guide](https://docs.genymotion.com/usage/desktop/license_registration/) 明載需連線至 Genymotion 帳號驗證授權，離線超過 15 天必須重新連網） | **已證實**（官方 [GMTool 文件](https://docs.genymotion.com/tools/desktop/gmtool/)提供 `gmtool admin start/stop` 與 ADB serial 支援；註：Personal Use 部分進階功能可能受限） |
| **Android 系統映像 + Google Play 商店／Services** | 透過 Genymotion 雲端目錄動態下載 + Open GApps | Genymobile SAS（OS 映像）；Open GApps（第三方）；官方說明：[Google Play Store / Open GApps](https://docs.genymotion.com/features/opengapps/) | **缺證**（無獨立靜態離線映像與合法 GMS 封包雜湊） | 官方文件明載：「*for Intellectual Property reasons, Google Apps and Google Play services are not included in Genymotion virtual devices by default*」，須由使用者自負風險另行下載安裝 Open GApps | 免費但明確免責（`USE AT YOUR OWN RISK!`）；Open GApps 非 Google 官方授權之 GMS 散佈管道 | **明確不符**（無官方授權之 GMS / Google Play 來源） | **明確不符**（預設不含 GMS，且依 P0 停止條件嚴禁以事後下載或非官方 GApps 替代合法授權內含） | **明確不符**（建立裝置下載 OVA 映像及安裝 Open GApps 均依賴網路） | **已證實**（裝置啟動後支援 ADB） |

---

### 3.5 候選 E：其他市面方案對照（排除項目）

| 候選方案 | 供應者與官方來源 URL | 版本與官方雜湊 | 適用條款與費用 | 免費日常遊玩 | 單包離線內含 | 強制首次連網啟用 | 公開啟停與 ADB | 排除原因摘要 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| **MuMuPlayer Pro（macOS）** | NetEase；[mumuplayer.com](https://www.mumuplayer.com/)、[macOS Support](https://www.mumuplayer.com/help/mac/) | 滾動發佈；官方公開雜湊：**缺證** | 商業訂閱制（短期試用後付費）；專有軟體，禁止轉讓、出租或再散佈 | **明確不符**（付費訂閱，不符免費條件） | **明確不符**（專有閉源，禁止重包或移植付費元件） | **明確不符**（需登入帳號驗證會員授權） | **缺證**（非公開授權第三方打包使用之開源 runtime） | 違反「免費」與「不可移植／重包付費元件」之核心前提。 |
| **Google Play Games on PC** | Google LLC；[play.google.com/googleplaygames](https://play.google.com/googleplaygames)、[官方安裝需求](https://support.google.com/googleplay/answer/11358888) | 僅 Windows 發行；macOS：**不適用** | Google 專有服務條款；僅支援 Windows PC | **明確不符**（不支援 macOS / Apple Silicon） | **明確不符**（無 macOS 版本且不可重包） | **明確不符**（需登入 Google 帳號並線上安裝） | **明確不符**（非公開本機 macOS VM runtime） | 官方無 macOS Apple Silicon 支援。 |
| **NoxPlayer / LDPlayer** | BigNox / XUANZHI（專有閉源軟體） | 無 Apple Silicon 原生支援；官方雜湊：**缺證** | 專有閉源 EULA，禁止修改與再散佈 | **明確不符**（不支援 Apple Silicon macOS） | **明確不符**（專有閉源且無目標平台版本） | **缺證** | **明確不符** | LDPlayer 僅支援 Windows；NoxPlayer 不支援 Apple Silicon M 系列架構。 |

---

## 4. 候選方案總覽矩陣

| 候選方案 | 免費日常遊玩 | 單包離線內含 | 無首次連網依賴 | 公開啟停與 ADB | 官方 Google Play / GMS 合法來源 | P0 閘門判定 |
| --- | --- | --- | --- | --- | --- | --- |
| **A. Google Android Emulator + ARM64 Play Image + ADB** | **明確不符**（SDK §3.1、§4.7） | **明確不符**（SDK §3.4） | **已證實**（映像本體） | **已證實** | **明確不符**（僅限開發，禁再散佈） | **未通過** |
| **B. 開源虛擬化（QEMU / Cuttlefish / Virtualization.framework）+ AOSP** | **已證實**（不含 GMS） | **已證實**（不含 GMS） | **已證實** | **已證實** | **明確不符**（AOSP 不含 GMS） | **未通過** |
| **C. BlueStacks Air / Desktop** | **已證實**（原版自用） | **明確不符**（ToS 禁散佈） | **缺證** | **缺證** | **明確不符**（不可合法重包內含） | **未通過** |
| **D. Genymotion Desktop** | **缺證**（Personal Use 限非商） | **明確不符**（ToS 禁散佈） | **明確不符**（15 天連網驗證） | **已證實**（`gmtool`/ADB） | **明確不符**（不含 GMS，用 Open GApps） | **未通過** |
| **E. MuMuPlayer Pro / Play Games PC / Nox / LDPlayer** | **明確不符** | **明確不符** | **明確不符** | **明確不符**／**缺證** | **明確不符** | **未通過** |

---

## 5. 停止條件執行紀錄與恢復開發前提

### 5.1 既有原型與禁令遵守確認
- **既有原型保留**：未更動 `src/main.rs`、`src/engine.rs`、`Cargo.toml`、`Cargo.lock` 與 `.gitignore`，既有 Rust 單元測試維持 `3 passed; 0 failed`。
- **不進入 P1**：因 P0 未通過，本次交付嚴格止步於 P0，不建立任何離線安裝包或打包受限映像。
- **不規避條款**：不抽取 GMS APK、不內嵌 Open GApps／非官方商店、不以執行期偷下載替代離線要求、不擅自修改產品需求。

### 5.2 恢復後續階段（解除阻塞）之必要前提（須由專案負責人決策）
在下列任一前提成立前，專案應維持停在 P0 並保留既有可驗證原型：
1. **取得合法可交付組合（維持原需求）**：取得供應者（特別是 Google 對 GMS / Play 商店及對應 ARM64 系統映像與引擎）明確書面授權或公開授權條款，允許免費日常遊玩且合法單包離線內含，並完成乾淨機斷網驗證；**或**
2. **正式修訂產品規格（由負責人拍板調整範圍）**：例如：
   - **方向一**：放棄「單包離線內含 Google Play 系統映像」，改採「使用者端自行安裝官方受支援環境，Orbit 僅作為輕量本地控制器／開發測試管理工具」（仍須明確界定用途符合對應 SDK 授權）；或
   - **方向二**：放棄官方 Google Play / GMS 依賴，改採純開源「QEMU / Cuttlefish / Virtualization.framework + 自建 AOSP ARM64 + Apache-2.0 ADB」離線單包（僅適用於不依賴 GMS / Play 商店之應用情境）。

---

## 6. 可重現查核方式

本目錄另提供唯讀查核腳本 [`scripts/verify_p0_sources.py`](../scripts/verify_p0_sources.py)，可由獨立審查者於相同 commit SHA 重跑驗證：

```sh
# 1. 驗證既有 Rust 原型回歸測試（不更動任何原型程式碼）
cargo test --locked --offline

# 2. 離線結構與隱私安全自檢 + 腳本錯誤處理單元測試
python3 scripts/verify_p0_sources.py --test --offline

# 3. 連線核對官方 Google SDK XML 清單雜湊、授權關鍵條款（§3.1/§3.4/§3.5/§4.7）、Genymotion 官方 SHA-256 與所有官方來源 URL
python3 scripts/verify_p0_sources.py --live
```
