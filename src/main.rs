mod engine;
use eframe::egui::*;
use engine::Engine;
use std::{process::Command, thread};
const MINT: Color32 = Color32::from_rgb(111, 234, 199);
const INK: Color32 = Color32::from_rgb(17, 23, 34);
struct Orbit {
    size: (u32, u32),
    landscape: bool,
    e: Engine,
    shot: Option<String>,
    frames: u32,
    name: String,
    msg: String,
    job: Option<thread::JoinHandle<Result<String, String>>>,
}
fn button(u: &mut Ui, t: &str) -> bool {
    u.add(
        Button::new(RichText::new(t).color(INK).strong())
            .fill(MINT)
            .corner_radius(9)
            .min_size(vec2(120., 38.)),
    )
    .clicked()
}
impl Orbit {
    fn display_panel(&mut self, u: &mut Ui) {
        Frame::new()
            .fill(Color32::from_rgb(30, 38, 53))
            .inner_margin(16)
            .corner_radius(12)
            .show(u, |u| {
                u.set_width(u.available_width());
                u.horizontal_wrapped(|u| {
                    u.heading("遊戲畫面");
                    for (label, w, h) in [
                        ("1080p  ·  1920 × 1080", 1920, 1080),
                        ("2K  ·  2560 × 1440", 2560, 1440),
                        ("4K  ·  3840 × 2160", 3840, 2160),
                    ] {
                        u.selectable_value(&mut self.size, (w, h), label);
                    }
                });
                u.horizontal_wrapped(|u| {
                    u.label("自訂解析度");
                    let (w, h) = if self.landscape {
                        (&mut self.size.0, &mut self.size.1)
                    } else {
                        (&mut self.size.1, &mut self.size.0)
                    };
                    u.add(DragValue::new(w).range(320..=7680).suffix(" px"));
                    u.label("×");
                    u.add(DragValue::new(h).range(320..=7680).suffix(" px"));
                    u.selectable_value(&mut self.landscape, true, "橫向");
                    u.selectable_value(&mut self.landscape, false, "直向");
                });
                if self.size.0 <= self.size.1 {
                    u.colored_label(Color32::YELLOW, "橫向的寬度需大於高度，直向則相反。");
                } else {
                    u.label("啟動後按「重新整理」，在目標裝置下套用設定。部分遊戲會鎖定方向。");
                }
            });
    }
    fn run(&mut self, f: impl FnOnce(Engine) -> Result<String, String> + Send + 'static) {
        let e = self.e.clone();
        self.job = Some(thread::spawn(move || f(e)));
        self.msg = "處理中…".into();
    }
}
impl eframe::App for Orbit {
    fn update(&mut self, c: &Context, _: &mut eframe::Frame) {
        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            self.msg = match self.job.take().unwrap().join() {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => format!("未完成 · {e}"),
                _ => "操作中斷".into(),
            };
            self.e = Engine::detect();
        }
        if self.job.is_some() {
            c.request_repaint_after(std::time::Duration::from_millis(200))
        }
        CentralPanel::default().frame(Frame::new().fill(INK).inner_margin(32)).show(c,|u|{
 u.spacing_mut().item_spacing=vec2(12.,12.);
 u.spacing_mut().button_padding=vec2(15.,9.);
 u.horizontal(|u|{
 u.label(RichText::new("Orbit").size(29.).color(MINT).strong());
 u.label("  /   Android 裝置管理");
 u.with_layout(Layout::right_to_left(Align::Center),|u|{
 if u.button("重新整理").clicked(){self.e=Engine::detect()}
 u.label(if self.e.is_ready(){"已找到引擎"}else{"尚未設定"});});});
 u.separator();
 ScrollArea::vertical().show(u,|u|{
 u.add_enabled_ui(self.job.is_none(),|u|{
 let ready=self.e.is_ready();
 let (r,_)=u.allocate_exact_size(vec2(u.available_width(),176.),Sense::hover());
 let p=u.painter_at(r);p.rect_filled(r,18,Color32::from_rgb(36,53,78));
 let mid=r.right_center()-vec2(115.,0.);
 for i in 0..4 {p.circle_stroke(mid,48.+i as f32*24.,Stroke::new(1.,Color32::from_rgb(68,100,130)));}
 p.circle_filled(mid,34.,MINT);p.circle_filled(mid+vec2(3.,-6.),30.,Color32::from_rgb(53,129,147));
 p.circle_filled(mid+vec2(0.,-72.),6.,Color32::WHITE);
 for (y,t,size,col) in [(26.,"ANDROID    /    ARM64",13.,MINT),(58.,if ready{"管理你的模擬器"}else{"設定第一台模擬器"},28.,Color32::WHITE),(113.,"使用 Google Play 系統映像，在獨立視窗執行 Android。",15.,Color32::LIGHT_GRAY)]{
 p.text(r.min+vec2(28.,y),Align2::LEFT_TOP,t,FontId::proportional(size),col);}
 self.display_panel(u);
 if !ready || (self.e.sdkmanager.is_none() && self.e.avds.is_empty()){
 u.add_space(4.);
 u.heading("準備 Android 環境");
 for (n,t) in [("01","安裝 Android Studio，完成首次啟動精靈。"),("02","在 SDK Manager → SDK Tools 勾選 Emulator、Platform-Tools 和 Command-line Tools (latest)。"),("03","按 Apply 並確認授權，回到這裡按「重新整理」。建立裝置需要下載系統映像。")]{
 Frame::new().fill(Color32::from_rgb(30,38,53)).inner_margin(15).corner_radius(10).show(u,|u|{
 u.set_width(u.available_width());u.horizontal_wrapped(|u|{u.colored_label(MINT,n);u.label(t);});});}
 if button(u,"下載 Android Studio"){if let Err(e)=Command::new("open").arg("https://developer.android.com/studio").spawn(){self.msg=e.to_string()}}
 }
 if ready{
 u.heading("我的裝置");
 for a in self.e.avds.clone(){u.horizontal(|u|{
 u.label(&a);if button(u,"啟動"){self.run(move|e|e.launch(&a).map(|_|"已送出啟動要求，開機後請重新整理".into()))}
 });}
 if self.e.sdkmanager.is_some(){u.horizontal(|u|{u.text_edit_singleline(&mut self.name);if button(u,"下載並建立 Play 裝置"){let a=self.name.clone();self.run(move|e|e.create_play_avd(&a))}});}
 u.separator();u.heading("執行中的模擬器");
 let mut count=0;
 for d in self.e.devices.clone(){let s=d.serial;if !s.starts_with("emulator-")||d.state!="device"{continue}count+=1;
 u.label(&s);
 u.horizontal_wrapped(|u|{
 let (w,h)=self.size;
 let landscape=self.landscape;
 if u.add_enabled(w>h,Button::new(RichText::new("套用顯示設定").color(INK)).fill(MINT)).clicked(){
 let (w,h)=if landscape{(w,h)}else{(h,w)};let id=s.clone();self.run(move|e|e.display(&id,w,h,landscape));
 }
 if u.button("還原顯示").clicked(){let id=s.clone();self.run(move|e|e.reset_display(&id));}
 if u.button("切換全螢幕").on_hover_text("控制模擬器視窗，需要 macOS 輔助使用權限").clicked(){
 let id=s.clone();self.run(move|_|toggle_fullscreen(&id));
 }
 });
 u.horizontal_wrapped(|u|{
 for (t,k) in [("Google Play","play"),("安裝 APK","apk"),("返回","4"),("主畫面","3"),("最近使用","187"),("關機","stop")]{
 if u.button(t).clicked(){let id=s.clone();self.run(move|e|match k{
 "play"=>e.open_play_store(&id),"stop"=>e.stop(&id),"apk"=>{
 let o=Command::new("osascript").args(["-e","POSIX path of (choose file of type {\"apk\"})"]).output().map_err(|x|x.to_string())?;
 if !o.status.success(){return Ok("已取消".into())}
 e.install_apk(&id,std::path::Path::new(String::from_utf8_lossy(&o.stdout).trim()))},
 _=>e.key(&id,k)}.map(|_|format!("{t} · 已送出")))}
 }});}
 if count==0{u.label("尚無連線裝置 · ADB 預設埠參考 5555");}
 }
 });u.colored_label(MINT,&self.msg);
 });});
        if let Some(path) = &self.shot {
            self.frames += 1;
            c.request_repaint();
            if self.frames == 120 {
                c.send_viewport_cmd(ViewportCommand::Screenshot(Default::default()))
            }
            c.input(|i| {
                for ev in &i.events {
                    if let Event::Screenshot { image, .. } = ev {
                        image::save_buffer(
                            path,
                            image.as_raw(),
                            image.width() as u32,
                            image.height() as u32,
                            image::ColorType::Rgba8,
                        )
                        .unwrap();
                        c.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
            });
        }
    }
}
fn toggle_fullscreen(serial: &str) -> Result<String, String> {
    let port = serial
        .strip_prefix("emulator-")
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("無法辨識模擬器")?;
    let script = r#"on run argv
    set portText to item 1 of argv
    tell application "System Events"
        set candidates to every application process whose name contains "qemu" or name is "emulator" or name is "Android Emulator"
        repeat with proc in candidates
            repeat with win in windows of proc
                if (name of win as text) ends with (":" & portText) then
                    set activeState to value of attribute "AXFullScreen" of win
                    set value of attribute "AXFullScreen" of win to (not activeState)
                    delay 0.8
                    if (value of attribute "AXFullScreen" of win) is activeState then error "無法切換全螢幕"
                    if activeState then return "已離開全螢幕"
                    return "已進入全螢幕"
                end if
            end repeat
        end repeat
    end tell
    error "找不到對應的獨立模擬器視窗"
end run"#;
    let output = Command::new("osascript")
        .args(["-e", script, &port.to_string()])
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().into())
    } else {
        Err(format!(
            "請確認模擬器已在獨立視窗開啟，並允許 macOS 輔助使用權限。{}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}
fn main() -> eframe::Result {
    let shot = std::env::args().skip_while(|a| a != "--screenshot").nth(1);
    let mut opt = eframe::NativeOptions::default();
    opt.viewport = ViewportBuilder::default()
        .with_inner_size([900., 650.])
        .with_min_inner_size([680., 460.]);
    if shot.is_some() {
        opt.viewport = opt.viewport.with_active(false);
        #[cfg(target_os = "windows")]
        {
            opt.viewport = opt.viewport.with_window_level(WindowLevel::AlwaysOnBottom);
        }
        #[cfg(target_os = "macos")]
        {
            opt.event_loop_builder = Some(Box::new(|b| {
                use winit::platform::macos::EventLoopBuilderExtMacOS;
                b.with_activate_ignoring_other_apps(false);
            }));
        }
    }
    eframe::run_native(
        "Orbit",
        opt,
        Box::new(move |cc| {
            let mut fonts = FontDefinitions::default();
            if let Ok(bytes) = std::fs::read("/System/Library/Fonts/Hiragino Sans GB.ttc") {
                fonts
                    .font_data
                    .insert("han".into(), FontData::from_owned(bytes).into());
                fonts
                    .families
                    .get_mut(&FontFamily::Proportional)
                    .unwrap()
                    .push("han".into());
            }
            cc.egui_ctx.set_fonts(fonts);
            cc.egui_ctx
                .style_mut(|s| s.override_text_style = Some(TextStyle::Body));
            Ok(Box::new(Orbit {
                size: (1920, 1080),
                landscape: true,
                e: Engine::detect(),
                shot,
                frames: 0,
                name: "Orbit_35".into(),
                msg: String::new(),
                job: None,
            }))
        }),
    )
}
