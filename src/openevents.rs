//! Files and links the operating system hands to a running streamd.
//!
//! Windows and Linux pass them on the command line. macOS sends Apple events instead (Finder's
//! "Open With", a double-click on a `.streamd`, a `magnet:` link), which the windowing layer
//! ignores, so they are caught here and queued for the app to pick up.

use std::sync::Mutex;

static QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn push(arg: String) {
    if let Ok(mut q) = QUEUE.lock() {
        if q.len() < 64 {
            q.push(arg);
        }
    }
}

pub fn take() -> Vec<String> {
    QUEUE.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

/// `file:///a/b%20c` -> `/a/b c`. Anything else comes back unchanged.
pub fn decode_arg(arg: &str) -> String {
    let Some(rest) = arg.strip_prefix("file://") else { return arg.to_string() };
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let b = rest.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    let s = String::from_utf8_lossy(&out).to_string();
    // A Windows path arrives as `/C:/dir/file`.
    let w = s.as_bytes();
    if cfg!(windows) && w.len() > 2 && w[0] == b'/' && w[2] == b':' {
        return s[1..].to_string();
    }
    s
}

#[cfg(target_os = "macos")]
pub fn install() {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject};
    use objc2::{define_class, msg_send, sel, AnyThread};
    use objc2_foundation::NSString;

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "StreamdOpenEvents"]
        struct Opener;

        impl Opener {
            #[unsafe(method(handleOpen:withReplyEvent:))]
            fn handle_open(&self, event: &AnyObject, _reply: &AnyObject) {
                collect(event, true);
            }

            /// Posted just before Cocoa hands over the events that launched the app, and after it
            /// has set up its own handlers, so ours must be (re)installed here to win.
            #[unsafe(method(willFinish:))]
            fn will_finish(&self, _note: &AnyObject) {
                register(self);
            }

            #[unsafe(method(handleUrl:withReplyEvent:))]
            fn handle_url(&self, event: &AnyObject, _reply: &AnyObject) {
                collect(event, false);
            }
        }
    );

    /// The direct object ('----') is a list of file URLs for open events, or one URL string.
    fn collect(event: &AnyObject, list: bool) {
        unsafe {
            let direct: Option<Retained<AnyObject>> = msg_send![event, paramDescriptorForKeyword: 0x2d2d2d2du32];
            let Some(direct) = direct else { return };
            let n: isize = if list { msg_send![&*direct, numberOfItems] } else { 0 };
            let grab = |d: &AnyObject| {
                let s: Option<Retained<NSString>> = msg_send![d, stringValue];
                if let Some(s) = s {
                    push(s.to_string());
                }
            };
            if list && n > 0 {
                for i in 1..=n {
                    let item: Option<Retained<AnyObject>> = msg_send![&*direct, descriptorAtIndex: i];
                    if let Some(item) = item {
                        grab(&item);
                    }
                }
            } else {
                grab(&direct);
            }
        }
    }

    fn register(handler: &AnyObject) {
        let Some(class) = AnyClass::get(c"NSAppleEventManager") else { return };
        unsafe {
            let mgr: Retained<AnyObject> = msg_send![class, sharedAppleEventManager];
            // 'aevt'/'odoc' (open documents) and 'GURL'/'GURL' (open a URL such as magnet:).
            let _: () = msg_send![&*mgr, setEventHandler: handler, andSelector: sel!(handleOpen:withReplyEvent:), forEventClass: 0x61657674u32, andEventID: 0x6f646f63u32];
            let _: () = msg_send![&*mgr, setEventHandler: handler, andSelector: sel!(handleUrl:withReplyEvent:), forEventClass: 0x4755524cu32, andEventID: 0x4755524cu32];
        }
    }

    unsafe {
        let handler: Retained<Opener> = msg_send![Opener::alloc(), init];
        register(&handler);
        if let Some(center_class) = AnyClass::get(c"NSNotificationCenter") {
            let center: Retained<AnyObject> = msg_send![center_class, defaultCenter];
            let name = NSString::from_str("NSApplicationWillFinishLaunchingNotification");
            let none: *const AnyObject = std::ptr::null();
            let _: () = msg_send![&*center, addObserver: &*handler, selector: sel!(willFinish:), name: &*name, object: none];
        }
        // Neither the event manager nor the notification center keeps this alive.
        std::mem::forget(handler);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn install() {}

#[cfg(test)]
mod tests {
    use super::decode_arg;

    #[test]
    fn file_urls_become_paths() {
        assert_eq!(decode_arg("file:///Users/a/My%20Movie.streamd"), "/Users/a/My Movie.streamd");
        assert_eq!(decode_arg("file://localhost/tmp/x%2Fy"), "/tmp/x/y");
        assert_eq!(decode_arg("/plain/path"), "/plain/path");
        assert_eq!(decode_arg("magnet:?xt=urn:btih:abc"), "magnet:?xt=urn:btih:abc");
        assert_eq!(decode_arg("file:///tmp/100%"), "/tmp/100%");
    }
}
