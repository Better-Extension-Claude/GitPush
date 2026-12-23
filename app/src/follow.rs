//! Où est la discussion dans Claude, et suivi du bouton image par image quand Claude bouge.
//! Tout le calcul est commun aux extensions : `claudeext::follow`.

use claudeext::follow::{run, Layout as Claude};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, PostMessageW, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
};

/// La discussion, par rapport à la fenêtre de Claude (pixels physiques).
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Layout {
    /// Fenêtre de Claude mesurée (0 : aucune mesure).
    pub claude: isize,
    /// Distance entre le bord droit de la discussion et celui de Claude (largeur du panneau).
    pub gap: i32,
    /// Bas de l'en-tête, depuis le haut de Claude.
    pub top: i32,
    /// Bord gauche de la discussion, depuis la gauche de Claude.
    pub left: i32,
}

impl From<Claude> for Layout {
    fn from(l: Claude) -> Layout {
        Layout {
            claude: l.claude,
            gap: l.window.x + l.window.w - l.chat_right(),
            top: l.top,
            left: l.chat_left() - l.window.x,
        }
    }
}

#[derive(Default)]
pub struct Shared {
    pub layout: Layout,
}

/// Place du bouton depuis le bord droit de la discussion et le haut de Claude (donnée par `place`).
pub static OFFSET: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// Le bouton suit Claude : l'interface ne le replace pas (elle remet à faux à la fin).
pub static FOLLOWING: AtomicBool = AtomicBool::new(false);

/// Poste `changed` à `button` quand la discussion change ; quand elle bouge, déplace `button` à
/// chaque image, puis poste `followed`.
pub fn start(button: isize, changed: u32, followed: u32) -> Arc<Mutex<Shared>> {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let out = shared.clone();
    std::thread::spawn(move || {
        let button = button as HWND;
        let post = |msg: u32| unsafe { PostMessageW(button, msg, 0, 0) };
        let mut was_moving = false;
        run(
            |layout, moving| {
                let Some(l) = layout else { return };
                // Toujours calculée depuis le bord de la discussion, jamais depuis la place actuelle
                // du bouton : l'interface a pu le déplacer entre-temps.
                let offset = *OFFSET.lock().unwrap();
                if let Some((dx, dy)) = offset.filter(|_| unsafe { IsWindowVisible(button) } != 0) {
                    FOLLOWING.store(true, Ordering::SeqCst);
                    let flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER;
                    unsafe { SetWindowPos(button, std::ptr::null_mut(), l.chat_right() + dx, l.window.y + dy, 0, 0, flags) };
                    was_moving = true;
                }
                if !moving {
                    out.lock().unwrap().layout = l.into();
                    crate::debug(format!("discussion : {:?}", Layout::from(l)));
                    post(if std::mem::take(&mut was_moving) { followed } else { changed });
                }
            },
            |_, _| {},
        );
    });
    shared
}
