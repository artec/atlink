//! 主线程上的原生提示框。命令行启动时不能依赖 macOS 推断应用图标。
use super::*;

const ICON: &[u8] = include_bytes!("../../../assets/ATLink.icns");

unsafe fn brand_icon() -> Result<Id, String> {
    unsafe {
        let data = msg2_ptr_len_id(
            cls("NSData")?,
            sel("dataWithBytes:length:"),
            ICON.as_ptr().cast(),
            ICON.len(),
        );
        let image = msg1_id_id(
            msg0_id(cls("NSImage")?, sel("alloc")),
            sel("initWithData:"),
            data,
        );
        Ok(msg0_id(image, sel("autorelease")))
    }
}

unsafe fn branded_alert(title: &str, body: &str) -> Result<Id, String> {
    unsafe {
        let icon = brand_icon()?;
        let alert = msg0_id(cls("NSAlert")?, sel("new"));
        if !icon.is_null() {
            msg1_bool(icon, sel("setTemplate:"), NO);
            msg1_id(alert, sel("setIcon:"), icon);
        }
        msg1_id(alert, sel("setMessageText:"), ns_string(title));
        msg1_id(alert, sel("setInformativeText:"), ns_string(body));
        Ok(msg0_id(alert, sel("autorelease")))
    }
}

pub(super) fn show_alert(title: &str, body: &str) {
    unsafe {
        if let Ok(alert) = branded_alert(title, body) {
            msg1_id_id(alert, sel("addButtonWithTitle:"), ns_string("好"));
            activate_app_for_alert();
            msg0_isize(alert, sel("runModal"));
        }
    }
}

pub(super) fn confirm_update(target: Option<&str>, notes: &str) -> bool {
    unsafe {
        let Ok(alert) = update_alert(env!("CARGO_PKG_VERSION"), target, notes) else {
            return false;
        };
        activate_app_for_alert();
        msg0_isize(alert, sel("runModal")) == NS_ALERT_FIRST_BUTTON_RETURN
    }
}

unsafe fn update_alert(current: &str, target: Option<&str>, notes: &str) -> Result<Id, String> {
    unsafe {
        let target = target.filter(|v| !v.is_empty()).unwrap_or("最新版");
        // 长预发布号交给 NSAlert 换行，避免固定列截断版本信息。
        let compact = [current, target]
            .iter()
            .all(|v| v.len() <= 8 && v.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
        let body = if compact {
            notes.to_owned()
        } else {
            format!("当前版本 {current}\n新版本 {target}\n\n{notes}")
                .trim_end()
                .to_owned()
        };
        let alert = branded_alert("ATLink 有新版本", &body)?;
        let view = msg0_id(msg0_id(cls("NSView")?, sel("new")), sel("autorelease"));
        frame(view, 0., 0., 228., if compact { 114. } else { 44. });
        let colors = cls("NSColor")?;
        let purple = msg0_id(colors, sel("systemPurpleColor"));
        let primary = msg0_id(colors, sel("labelColor"));
        if compact {
            let card = version_card(purple)?;
            msg1_id(view, sel("addSubview:"), card);
            let content = msg0_id(card, sel("contentView"));
            label(content, "当前版本", primary, 11., 3., 38., 94.)?;
            label(content, current, primary, 18., 3., 9., 94.)?;
            label(content, "新版本", purple, 11., 131., 38., 94.)?;
            label(content, target, purple, 18., 131., 9., 94.)?;
            label(content, "→", purple, 22., 97., 18., 34.)?;
        }
        label(
            view,
            "后台下载并验证签名和哈希值，",
            primary,
            12.,
            0.,
            20.,
            228.,
        )?;
        label(view, "助手空闲时自动更新。", primary, 12., 0., 3., 228.)?;
        msg1_id(alert, sel("setAccessoryView:"), view);
        msg1_id_id(alert, sel("addButtonWithTitle:"), ns_string("立即更新"));
        let cancel = msg1_id_id(alert, sel("addButtonWithTitle:"), ns_string("稍后再说"));
        msg1_id(cancel, sel("setKeyEquivalent:"), ns_string("\x1b"));
        Ok(alert)
    }
}

unsafe fn version_card(purple: Id) -> Result<Id, String> {
    unsafe {
        let card = msg0_id(msg0_id(cls("NSBox")?, sel("new")), sel("autorelease"));
        msg1_isize(card, sel("setBoxType:"), 4); // NSBoxCustom
        msg1_isize(card, sel("setTitlePosition:"), 0);
        msg1_isize(card, sel("setBorderType:"), 0);
        msg1_size_void(
            card,
            sel("setContentViewMargins:"),
            NSSize {
                width: 0.,
                height: 0.,
            },
        );
        let radius: unsafe extern "C" fn(Id, Sel, f64) =
            std::mem::transmute(objc_msgSend as *const ());
        radius(card, sel("setCornerRadius:"), 12.);
        msg1_id(
            card,
            sel("setFillColor:"),
            msg1_f64_id(purple, sel("colorWithAlphaComponent:"), 0.10),
        );
        frame(card, 0., 48., 228., 66.);
        Ok(card)
    }
}

unsafe fn label(
    parent: Id,
    text: &str,
    color: Id,
    size: f64,
    x: f64,
    y: f64,
    width: f64,
) -> Result<(), String> {
    unsafe {
        let field = msg1_id_id(
            cls("NSTextField")?,
            sel("labelWithString:"),
            ns_string(text),
        );
        let font = if size >= 18. {
            "boldSystemFontOfSize:"
        } else {
            "systemFontOfSize:"
        };
        msg1_id(
            field,
            sel("setFont:"),
            msg1_f64_id(cls("NSFont")?, sel(font), size),
        );
        msg1_id(field, sel("setTextColor:"), color);
        msg1_isize(field, sel("setAlignment:"), 1); // NSTextAlignmentCenter
        frame(field, x, y, width, size + 5.);
        msg1_id(parent, sel("addSubview:"), field);
        Ok(())
    }
}

unsafe fn frame(view: Id, x: f64, y: f64, width: f64, height: f64) {
    #[repr(C)]
    struct Rect {
        origin: NSPoint,
        size: NSSize,
    }
    unsafe {
        let set: unsafe extern "C" fn(Id, Sel, Rect) =
            std::mem::transmute(objc_msgSend as *const ());
        set(
            view,
            sel("setFrame:"),
            Rect {
                origin: NSPoint { x, y },
                size: NSSize { width, height },
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_alert_icon_decodes_without_an_app_bundle() {
        unsafe {
            let pool = objc_autoreleasePoolPush();
            let icon = brand_icon().unwrap();
            let valid = !icon.is_null() && msg0_bool(icon, sel("isValid")) == YES;
            objc_autoreleasePoolPop(pool);
            assert!(valid);
        }
    }
}
