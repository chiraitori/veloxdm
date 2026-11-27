use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, AtomicIsize, Ordering},
};

/// Commands emitted from the native Windows system tray icon menu into GPUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    OpenAddUrl,
    PauseAll,
    ResumeAll,
    OpenOptions,
    ExitApp,
}

/// Reliably activates and raises any native Win32 window (e.g. Download File Info or
/// Progress Popup) above foreground browser windows without leaving it pinned always-on-top.
pub fn bring_hwnd_to_front(raw: isize) {
    #[cfg(windows)]
    win_impl::bring_hwnd_to_front(raw);
    #[cfg(not(windows))]
    let _ = raw;
}

/// Opens the native Windows Save As dialog (`comdlg32::GetSaveFileNameW`, zero console window)
/// for the IDM "Download File Info" `[ ... ]` Browse button.
pub fn pick_save_as_path(
    owner_hwnd: isize,
    current_dir: &std::path::Path,
    current_filename: &str,
) -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        win_impl::pick_save_as_path(owner_hwnd, current_dir, current_filename)
    }
    #[cfg(not(windows))]
    {
        let _ = (owner_hwnd, current_dir, current_filename);
        None
    }
}

/// Manages a native Windows notification-area (`systray`) icon and IDM-style context menu.
#[derive(Clone)]
pub struct TrayController {
    inner: Arc<TrayShared>,
}

struct TrayShared {
    main_hwnd: AtomicIsize,
    tray_hwnd: AtomicIsize,
    visible: AtomicBool,
    minimize_to_tray: AtomicBool,
    force_exit: AtomicBool,
    tooltip: StdMutex<String>,
    balloon: StdMutex<(String, String)>,
    commands: StdMutex<Vec<TrayCommand>>,
}

impl TrayController {
    pub fn spawn(main_hwnd: isize, show_systray: bool, minimize_to_tray: bool) -> Self {
        let shared = Arc::new(TrayShared {
            main_hwnd: AtomicIsize::new(main_hwnd),
            tray_hwnd: AtomicIsize::new(0),
            visible: AtomicBool::new(show_systray),
            minimize_to_tray: AtomicBool::new(minimize_to_tray),
            force_exit: AtomicBool::new(false),
            tooltip: StdMutex::new("VeloxDM — Download Manager".to_string()),
            balloon: StdMutex::new((String::new(), String::new())),
            commands: StdMutex::new(Vec::new()),
        });

        #[cfg(windows)]
        win_impl::spawn_tray_thread(shared.clone());

        Self { inner: shared }
    }

    pub fn sync_preferences(&self, show_systray: bool, minimize_to_tray: bool) {
        self.inner
            .minimize_to_tray
            .store(minimize_to_tray, Ordering::Release);
        let prev = self.inner.visible.swap(show_systray, Ordering::AcqRel);
        if prev != show_systray {
            #[cfg(windows)]
            win_impl::post_set_visible(&self.inner, show_systray);
        }
    }

    pub fn set_tooltip(&self, tip: &str) {
        {
            let mut guard = self.inner.tooltip.lock().unwrap();
            if *guard == tip {
                return;
            }
            *guard = tip.to_string();
        }
        #[cfg(windows)]
        if self.inner.visible.load(Ordering::Acquire) {
            win_impl::post_update_tip(&self.inner);
        }
    }

    pub fn hide_main_window(&self) {
        #[cfg(windows)]
        win_impl::hide_hwnd(self.inner.main_hwnd.load(Ordering::Acquire));
    }

    pub fn show_main_window(&self) {
        #[cfg(windows)]
        win_impl::restore_and_focus_hwnd(self.inner.main_hwnd.load(Ordering::Acquire));
    }

    pub fn is_window_hidden(&self) -> bool {
        #[cfg(windows)]
        {
            win_impl::is_hwnd_hidden(self.inner.main_hwnd.load(Ordering::Acquire))
        }
        #[cfg(not(windows))]
        false
    }

    pub fn show_balloon(&self, title: &str, body: &str) {
        {
            let mut guard = self.inner.balloon.lock().unwrap();
            *guard = (title.to_string(), body.to_string());
        }
        #[cfg(windows)]
        if self.inner.visible.load(Ordering::Acquire) {
            win_impl::post_balloon(&self.inner);
        }
    }

    /// Evaluates whether closing the main window should terminate the app (`true`)
    /// or minimize/hide it to the system tray (`false`).
    pub fn should_allow_close(&self) -> bool {
        let allow = self.inner.force_exit.load(Ordering::Acquire)
            || !self.inner.visible.load(Ordering::Acquire)
            || !self.inner.minimize_to_tray.load(Ordering::Acquire);

        if allow {
            self.remove();
            true
        } else {
            self.hide_main_window();
            false
        }
    }

    pub fn drain_commands(&self) -> Vec<TrayCommand> {
        let mut guard = self.inner.commands.lock().unwrap();
        std::mem::take(&mut *guard)
    }

    pub fn remove(&self) {
        self.inner.visible.store(false, Ordering::Release);
        #[cfg(windows)]
        win_impl::post_exit(&self.inner);
    }
}

#[cfg(windows)]
mod win_impl {
    use super::{TrayCommand, TrayShared};
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CW_USEDEFAULT, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, HICON,
        HWND_NOTOPMOST, HWND_TOPMOST, IMAGE_ICON, IsIconic, IsWindowVisible, LR_DEFAULTSIZE,
        LR_SHARED, LoadImageW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
        RegisterClassExW, RegisterWindowMessageW, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOMOVE,
        SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        TrackPopupMenuEx, TranslateMessage, WM_CLOSE, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
        WM_RBUTTONUP, WM_USER, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
    };

    const TRAY_ICON_ID: u32 = 1;
    const WM_TRAY_CALLBACK: u32 = WM_USER + 10;
    const WM_APP_SET_TRAY: u32 = WM_USER + 11;
    const WM_APP_UPDATE_TIP: u32 = WM_USER + 12;
    const WM_APP_EXIT: u32 = WM_USER + 13;
    const WM_APP_BALLOON: u32 = WM_USER + 14;

    const CMD_TOGGLE_VIS: usize = 1001;
    const CMD_ADD_URL: usize = 1002;
    const CMD_PAUSE_ALL: usize = 1003;
    const CMD_RESUME_ALL: usize = 1004;
    const CMD_OPTIONS: usize = 1005;
    const CMD_EXIT: usize = 1006;

    struct ThreadState {
        shared: Arc<TrayShared>,
        icon: HICON,
        taskbar_created: u32,
        icon_added: bool,
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn write_tip(buf: &mut [u16; 128], text: &str) {
        buf.fill(0);
        for (i, ch) in text.encode_utf16().take(127).enumerate() {
            buf[i] = ch;
        }
    }

    fn write_utf16_slice(buf: &mut [u16], text: &str) {
        buf.fill(0);
        let max_len = buf.len().saturating_sub(1);
        for (i, ch) in text.encode_utf16().take(max_len).enumerate() {
            buf[i] = ch;
        }
    }

    pub fn is_hwnd_hidden(raw: isize) -> bool {
        if raw == 0 {
            return false;
        }
        let hwnd = raw as HWND;
        unsafe { IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 }
    }

    pub fn hide_hwnd(raw: isize) {
        if raw == 0 {
            return;
        }
        unsafe {
            ShowWindow(raw as HWND, SW_HIDE);
        }
    }

    pub fn restore_and_focus_hwnd(raw: isize) {
        bring_hwnd_to_front(raw);
    }

    pub fn bring_hwnd_to_front(raw: isize) {
        if raw == 0 {
            return;
        }
        let hwnd = raw as HWND;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            SetForegroundWindow(hwnd);
        }
    }

    pub fn post_set_visible(shared: &TrayShared, show: bool) {
        let th = shared.tray_hwnd.load(Ordering::Acquire);
        if th != 0 {
            unsafe {
                PostMessageW(th as HWND, WM_APP_SET_TRAY, usize::from(show), 0);
            }
        }
    }

    pub fn post_update_tip(shared: &TrayShared) {
        let th = shared.tray_hwnd.load(Ordering::Acquire);
        if th != 0 {
            unsafe {
                PostMessageW(th as HWND, WM_APP_UPDATE_TIP, 0, 0);
            }
        }
    }

    pub fn post_exit(shared: &TrayShared) {
        let th = shared.tray_hwnd.load(Ordering::Acquire);
        if th != 0 {
            unsafe {
                PostMessageW(th as HWND, WM_APP_EXIT, 0, 0);
            }
        }
    }

    pub fn post_balloon(shared: &TrayShared) {
        let th = shared.tray_hwnd.load(Ordering::Acquire);
        if th != 0 {
            unsafe {
                PostMessageW(th as HWND, WM_APP_BALLOON, 0, 0);
            }
        }
    }

    pub fn spawn_tray_thread(shared: Arc<TrayShared>) {
        let _ = std::thread::Builder::new()
            .name("velox-tray".to_string())
            .spawn(move || unsafe { run_tray_loop(shared) });
    }

    unsafe fn make_nid(hwnd: HWND, st: &ThreadState) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = st.icon;
        let tip = st.shared.tooltip.lock().unwrap().clone();
        write_tip(&mut nid.szTip, &tip);
        nid
    }

    unsafe fn ensure_icon(hwnd: HWND, st: &mut ThreadState, show: bool) {
        if show && !st.icon_added {
            let nid = unsafe { make_nid(hwnd, st) };
            if unsafe { Shell_NotifyIconW(NIM_ADD, &nid) } != 0 {
                st.icon_added = true;
            }
        } else if !show && st.icon_added {
            let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_ICON_ID;
            unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
            st.icon_added = false;
        }
    }

    unsafe fn update_tip(hwnd: HWND, st: &ThreadState) {
        if !st.icon_added {
            return;
        }
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_TIP;
        let tip = st.shared.tooltip.lock().unwrap().clone();
        write_tip(&mut nid.szTip, &tip);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    }

    unsafe fn push_balloon(hwnd: HWND, st: &ThreadState) {
        if !st.icon_added {
            return;
        }
        let (title, body) = st.shared.balloon.lock().unwrap().clone();
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        write_utf16_slice(&mut nid.szInfoTitle, &title);
        write_utf16_slice(&mut nid.szInfo, &body);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    }

    unsafe fn show_context_menu(tray_hwnd: HWND, st: &mut ThreadState) {
        let main_raw = st.shared.main_hwnd.load(Ordering::Acquire);
        let main_hwnd = main_raw as HWND;
        let is_vis_unminimized = main_raw != 0
            && unsafe { IsWindowVisible(main_hwnd) } != 0
            && unsafe { IsIconic(main_hwnd) } == 0;

        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }

        let toggle_label = if is_vis_unminimized {
            "Hide to System Tray"
        } else {
            "Open VeloxDM"
        };
        let l_toggle = wide_z(toggle_label);
        let l_add = wide_z("Add URL...");
        let l_pause = wide_z("Pause All Downloads");
        let l_resume = wide_z("Resume All Downloads");
        let l_opts = wide_z("Options...");
        let l_exit = wide_z("Exit VeloxDM");

        unsafe {
            AppendMenuW(menu, MF_STRING, CMD_TOGGLE_VIS, l_toggle.as_ptr());
            AppendMenuW(menu, MF_STRING, CMD_ADD_URL, l_add.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, CMD_PAUSE_ALL, l_pause.as_ptr());
            AppendMenuW(menu, MF_STRING, CMD_RESUME_ALL, l_resume.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, CMD_OPTIONS, l_opts.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, CMD_EXIT, l_exit.as_ptr());
        }

        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
            SetForegroundWindow(tray_hwnd);
        }
        let selected = unsafe {
            TrackPopupMenuEx(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN | TPM_NONOTIFY,
                pt.x,
                pt.y,
                tray_hwnd,
                null(),
            )
        } as usize;
        unsafe {
            PostMessageW(tray_hwnd, 0, 0, 0);
            DestroyMenu(menu);
        }

        match selected {
            CMD_TOGGLE_VIS => {
                if is_vis_unminimized {
                    hide_hwnd(main_raw);
                } else {
                    restore_and_focus_hwnd(main_raw);
                    st.shared.commands.lock().unwrap().push(TrayCommand::ShowWindow);
                }
            }
            CMD_ADD_URL => {
                restore_and_focus_hwnd(main_raw);
                st.shared.commands.lock().unwrap().push(TrayCommand::OpenAddUrl);
            }
            CMD_PAUSE_ALL => {
                st.shared.commands.lock().unwrap().push(TrayCommand::PauseAll);
            }
            CMD_RESUME_ALL => {
                st.shared.commands.lock().unwrap().push(TrayCommand::ResumeAll);
            }
            CMD_OPTIONS => {
                restore_and_focus_hwnd(main_raw);
                st.shared.commands.lock().unwrap().push(TrayCommand::OpenOptions);
            }
            CMD_EXIT => {
                unsafe { ensure_icon(tray_hwnd, st, false) };
                st.shared.force_exit.store(true, Ordering::Release);
                st.shared.commands.lock().unwrap().push(TrayCommand::ExitApp);
                if main_raw != 0 {
                    unsafe { PostMessageW(main_hwnd, WM_CLOSE, 0, 0) };
                }
                unsafe { PostQuitMessage(0) };
            }
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA) }
            as *mut ThreadState;

        if !ptr.is_null() {
            let st = unsafe { &mut *ptr };
            if msg == WM_TRAY_CALLBACK {
                let event = (lparam as u32) & 0xFFFF;
                if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK || event == NIN_BALLOONUSERCLICK {
                    let main_raw = st.shared.main_hwnd.load(Ordering::Acquire);
                    restore_and_focus_hwnd(main_raw);
                    st.shared.commands.lock().unwrap().push(TrayCommand::ShowWindow);
                } else if event == WM_RBUTTONUP {
                    unsafe { show_context_menu(hwnd, st) };
                }
                return 0;
            }
            if msg == WM_APP_SET_TRAY {
                unsafe { ensure_icon(hwnd, st, wparam != 0) };
                return 0;
            }
            if msg == WM_APP_UPDATE_TIP {
                unsafe { update_tip(hwnd, st) };
                return 0;
            }
            if msg == WM_APP_BALLOON {
                unsafe { push_balloon(hwnd, st) };
                return 0;
            }
            if msg == WM_APP_EXIT {
                unsafe { ensure_icon(hwnd, st, false) };
                unsafe { PostQuitMessage(0) };
                return 0;
            }
            if st.taskbar_created != 0 && msg == st.taskbar_created {
                st.icon_added = false;
                if st.shared.visible.load(Ordering::Acquire) {
                    unsafe { ensure_icon(hwnd, st, true) };
                }
                return 0;
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe fn run_tray_loop(shared: Arc<TrayShared>) {
        let hinst = unsafe { GetModuleHandleW(null()) };
        let cls_name = wide_z("VeloxDM::TrayWindow");
        let win_name = wide_z("VeloxDM Tray");

        let mut icon = unsafe {
            LoadImageW(
                hinst,
                1usize as *const u16,
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            )
        } as HICON;
        if icon.is_null() {
            icon = unsafe {
                LoadImageW(null_mut(), 32512usize as *const u16, IMAGE_ICON, 0, 0, LR_SHARED)
            } as HICON;
        }

        let mut wc: WNDCLASSEXW = unsafe { zeroed() };
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(tray_wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = cls_name.as_ptr();
        unsafe { RegisterClassExW(&wc) };

        let tray_hwnd = unsafe {
            CreateWindowExW(
                0,
                cls_name.as_ptr(),
                win_name.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                0,
                0,
                null_mut(),
                null_mut(),
                hinst,
                null(),
            )
        };
        if tray_hwnd.is_null() {
            return;
        }

        let tb_msg = wide_z("TaskbarCreated");
        let taskbar_created = unsafe { RegisterWindowMessageW(tb_msg.as_ptr()) };

        let state_box = Box::new(ThreadState {
            shared: shared.clone(),
            icon,
            taskbar_created,
            icon_added: false,
        });
        let raw_ptr = Box::into_raw(state_box);
        unsafe {
            SetWindowLongPtrW(
                tray_hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                raw_ptr as isize,
            );
        }
        shared.tray_hwnd.store(tray_hwnd as isize, Ordering::Release);

        if shared.visible.load(Ordering::Acquire) {
            unsafe { ensure_icon(tray_hwnd, &mut *raw_ptr, true) };
        }

        let mut msg: MSG = unsafe { zeroed() };
        while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        unsafe {
            ensure_icon(tray_hwnd, &mut *raw_ptr, false);
            SetWindowLongPtrW(
                tray_hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                0,
            );
            drop(Box::from_raw(raw_ptr));
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(tray_hwnd);
        }
    }

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: isize,
        h_instance: isize,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: isize,
        lp_template_name: *const u16,
        pv_reserved: *mut std::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetSaveFileNameW(lpofn: *mut OpenFileNameW) -> i32;
    }

    pub fn pick_save_as_path(
        owner_hwnd: isize,
        current_dir: &std::path::Path,
        current_filename: &str,
    ) -> Option<std::path::PathBuf> {
        const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
        const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
        const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
        const OFN_EXPLORER: u32 = 0x0008_0000;

        let mut file_buf = vec![0u16; 4096];
        for (i, ch) in current_filename.encode_utf16().take(file_buf.len() - 1).enumerate() {
            file_buf[i] = ch;
        }
        let dir_wide = wide_z(&current_dir.to_string_lossy());
        let title_wide = wide_z("Save As");
        let filter_wide: Vec<u16> = "All Files (*.*)\0*.*\0\0".encode_utf16().collect();

        let mut ofn: OpenFileNameW = unsafe { zeroed() };
        ofn.l_struct_size = size_of::<OpenFileNameW>() as u32;
        ofn.hwnd_owner = owner_hwnd;
        ofn.lpstr_filter = filter_wide.as_ptr();
        ofn.n_filter_index = 1;
        ofn.lpstr_file = file_buf.as_mut_ptr();
        ofn.n_max_file = file_buf.len() as u32;
        ofn.lpstr_initial_dir = if current_dir.as_os_str().is_empty() {
            null()
        } else {
            dir_wide.as_ptr()
        };
        ofn.lpstr_title = title_wide.as_ptr();
        ofn.flags = OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | OFN_EXPLORER;

        let ok = unsafe { GetSaveFileNameW(&mut ofn) };
        if ok != 0 {
            let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
            let chosen = String::from_utf16_lossy(&file_buf[..end]);
            if !chosen.trim().is_empty() {
                return Some(std::path::PathBuf::from(chosen));
            }
        }
        None
    }
}
