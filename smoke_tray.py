"""Windows 实机托盘冒烟验证脚本（仅验证用，非应用代码）。

用法: python smoke_tray.py <exe_path>

通过 Win32 消息模拟窗口关闭与托盘菜单事件：
- PostMessageW(WM_CLOSE) 模拟点击窗口 X；
- PostMessageW(tray_icon_app, WM_USER_TRAYICON, 0, WM_LBUTTONUP) 模拟托盘左键；
- PostMessageW(tray_icon_app, WM_COMMAND, menu_id, 0) 模拟托盘菜单项点击。
菜单 ID 由 muda 的 Windows 计数器分配（Menu::new 与每个菜单项/分隔符各占 1 个 ID）；
初始菜单含 7 项（1001..1007），每次 sync_menu 重建增加 8 个 ID，因此同类菜单项
始终满足 id ≡ 起始值 (mod 8)。脚本按此探测真实 ID，并以可观测副作用确认生效。
"""
import ctypes
import os
import shutil
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes

u = ctypes.windll.user32
u.EnumWindows.argtypes = [ctypes.c_void_p, wintypes.LPARAM]
u.EnumWindows.restype = wintypes.BOOL
u.GetWindowTextW.argtypes = [ctypes.c_void_p, wintypes.LPWSTR, ctypes.c_int]
u.GetClassNameW.argtypes = [ctypes.c_void_p, wintypes.LPWSTR, ctypes.c_int]
u.IsWindowVisible.argtypes = [ctypes.c_void_p]
u.PostMessageW.argtypes = [ctypes.c_void_p, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
u.FindWindowW.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR]
u.FindWindowW.restype = ctypes.c_void_p
u.SendMessageW.argtypes = [ctypes.c_void_p, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
u.SendMessageW.restype = ctypes.c_void_p
u.GetMenuItemCount.argtypes = [ctypes.c_void_p]
u.GetMenuItemCount.restype = ctypes.c_int
u.GetMenuItemID.argtypes = [ctypes.c_void_p, ctypes.c_int]
u.GetMenuItemID.restype = ctypes.c_uint
u.GetMenuStringW.argtypes = [ctypes.c_void_p, ctypes.c_uint, wintypes.LPWSTR, ctypes.c_int, wintypes.UINT]

CB = ctypes.WINFUNCTYPE(wintypes.BOOL, ctypes.c_void_p, wintypes.LPARAM)
WM_CLOSE = 0x0010
WM_COMMAND = 0x0111
WM_LBUTTONUP = 0x0202
WM_RBUTTONUP = 0x0205
WM_USER_TRAYICON = 6002
MN_GETHMENU = 0x01E1
GWL_EXSTYLE = -20
WS_EX_TOOLWINDOW = 0x00000080
WS_EX_APPWINDOW = 0x00040000

ID_TUNNEL_ACTION = 1003  # 1 个隧道时「启动/停止 冒烟隧道」
ID_AUTOSTART = 1005
ID_QUIT = 1007
ID_STRIDE = 8  # 每次 sync_menu 重建消耗的 ID 数


class RECT(ctypes.Structure):
    _fields_ = [("left", ctypes.c_long), ("top", ctypes.c_long),
                ("right", ctypes.c_long), ("bottom", ctypes.c_long)]


u.GetWindowRect.argtypes = [ctypes.c_void_p, ctypes.POINTER(RECT)]
u.GetWindowLongW.argtypes = [ctypes.c_void_p, ctypes.c_int]


def find_window(predicate):
    found = []

    def cb(h, _):
        if predicate(h):
            found.append(h)
        return True

    u.EnumWindows(CB(cb), 0)
    return found[0] if found else None


def title(h):
    buf = ctypes.create_unicode_buffer(256)
    u.GetWindowTextW(h, buf, 256)
    return buf.value


def cls(h):
    buf = ctypes.create_unicode_buffer(256)
    u.GetClassNameW(h, buf, 256)
    return buf.value


def window_rect(h):
    r = RECT()
    u.GetWindowRect(h, ctypes.byref(r))
    return r


def wait_for(predicate, timeout=6.0):
    end = time.time() + timeout
    while time.time() < end:
        result = predicate()
        if result:
            return result
        time.sleep(0.1)
    return predicate()


def is_hidden_in_tray(h):
    """真正隐藏或移出屏幕且任务栏不显示。"""
    if not u.IsWindowVisible(h):
        return True
    r = window_rect(h)
    style = u.GetWindowLongW(h, GWL_EXSTYLE)
    return r.right <= 0 and (style & WS_EX_TOOLWINDOW) and not (style & WS_EX_APPWINDOW)


def is_shown_on_screen(h):
    r = window_rect(h)
    style = u.GetWindowLongW(h, GWL_EXSTYLE)
    return bool(u.IsWindowVisible(h)) and r.right > 0 and r.left >= -1000 and not (style & WS_EX_TOOLWINDOW)


def read_menu(tray_hwnd):
    """仅在不需要继续发送 WM_COMMAND 时用于查看菜单文本。"""
    u.PostMessageW(tray_hwnd, WM_USER_TRAYICON, 0, WM_RBUTTONUP)
    popup = wait_for(lambda: u.FindWindowW("#32768", None), timeout=3.0)
    assert popup, "托盘右键菜单未弹出"
    hmenu = u.SendMessageW(popup, MN_GETHMENU, 0, 0)
    items = []
    for i in range(u.GetMenuItemCount(hmenu)):
        mid = u.GetMenuItemID(hmenu, i)
        buf = ctypes.create_unicode_buffer(256)
        u.GetMenuStringW(hmenu, i, buf, 256, 0x400)  # MF_BYPOSITION
        items.append((mid, buf.value))
    u.PostMessageW(popup, WM_CLOSE, 0, 0)
    time.sleep(0.3)
    return items


def fire_menu(tray_hwnd, base_id, predicate, description, max_rebuilds=12):
    """按菜单重建步长探测目标菜单项 ID，直到出现可观测副作用。"""
    for k in range(max_rebuilds):
        mid = base_id + k * ID_STRIDE
        u.PostMessageW(tray_hwnd, WM_COMMAND, mid, 0)
        if wait_for(predicate, timeout=1.2):
            return mid
        time.sleep(0.2)
    raise AssertionError(f"托盘菜单事件未生效: {description}")


def main():
    exe = sys.argv[1]
    cfg_dir = os.path.join(os.environ["APPDATA"], "jump-tunnel")
    cfg_path = os.path.join(cfg_dir, "config.toml")
    created_cfg = not os.path.exists(cfg_path)
    original_cfg = None
    if not created_cfg:
        with open(cfg_path, "r", encoding="utf-8") as f:
            original_cfg = f.read()
    os.makedirs(cfg_dir, exist_ok=True)
    with open(cfg_path, "w", encoding="utf-8") as f:
        f.write(
            'version = 1\nautostart = false\n'
            '[[tunnels]]\nid = "smoke-tunnel"\nname = "冒烟隧道"\n'
            'mode = "background"\nlocal_host = "127.0.0.1"\nlocal_port = 13399\n'
            'jump_host = "jump.example.com"\njump_port = 22\njump_user = "ops"\n'
            'target_host = "10.0.0.5"\ntarget_port = 6622\ntarget_user = "deploy"\n'
            'remote_host = "127.0.0.1"\nremote_port = 3306\nextra_args = []\n'
        )

    fake_bin = tempfile.mkdtemp(prefix="jump-smoke-ssh-")
    marker = os.path.join(fake_bin, "started.txt")
    heartbeat = os.path.join(fake_bin, "heartbeat.txt")
    fake_src = os.path.join(fake_bin, "fake_ssh.rs")
    with open(fake_src, "w", encoding="utf-8") as f:
        f.write(
            'use std::{env, fs::OpenOptions, io::Write, thread, time::Duration};\n'
            'fn main() {\n'
            '    if env::args().any(|a| a == "-V") { println!("OpenSSH_fake"); return; }\n'
            '    let marker = env::var("JUMP_SMOKE_MARKER").unwrap();\n'
            '    let hb = env::var("JUMP_SMOKE_HEARTBEAT").unwrap();\n'
            '    let mut m = OpenOptions::new().append(true).create(true).open(marker).unwrap();\n'
            '    writeln!(m, "started").unwrap();\n'
            '    for _ in 0..1200 {\n'
            '        let mut h = OpenOptions::new().append(true).create(true).open(&hb).unwrap();\n'
            '        writeln!(h, "tick").unwrap();\n'
            '        thread::sleep(Duration::from_millis(50));\n'
            '    }\n'
            '}\n'
        )
    subprocess.run(
        ["rustc", "-O", fake_src, "-o", os.path.join(fake_bin, "ssh.exe")],
        check=True,
        capture_output=True,
    )
    env = os.environ.copy()
    env["PATH"] = fake_bin + os.pathsep + env["PATH"]
    env["JUMP_SMOKE_MARKER"] = marker
    env["JUMP_SMOKE_HEARTBEAT"] = heartbeat

    proc = subprocess.Popen([exe], env=env)
    try:
        app_hwnd = wait_for(
            lambda: find_window(lambda h: title(h) == "Jump Tunnel" and u.IsWindowVisible(h))
        )
        assert app_hwnd, "主窗口未出现"
        tray_hwnd = wait_for(lambda: find_window(lambda h: cls(h) == "tray_icon_app"))
        assert tray_hwnd, "托盘图标窗口未出现"
        print(f"[OK] 启动: pid={proc.pid} app_hwnd={hex(app_hwnd)} tray_hwnd={hex(tray_hwnd)}")
        assert u.IsWindowVisible(app_hwnd), "主窗口初始不可见"

        # 1. 模拟窗口关闭 -> 移出屏幕且任务栏不显示
        u.PostMessageW(app_hwnd, WM_CLOSE, 0, 0)
        assert wait_for(lambda: is_hidden_in_tray(app_hwnd)), "关闭后窗口未隐藏到托盘"
        r = window_rect(app_hwnd)
        time.sleep(1.0)
        print(f"[OK] 模拟关闭: 主窗口已移出屏幕 (left={r.left}, right={r.right}) 且无任务栏按钮")

        # 2. 托盘左键 -> 显示窗口
        u.PostMessageW(tray_hwnd, WM_USER_TRAYICON, 0, WM_LBUTTONUP)
        restored = wait_for(lambda: is_shown_on_screen(app_hwnd), timeout=4.0)
        print(f"[{'OK' if restored else 'FAIL'}] 托盘左键「显示窗口」: shown={restored}")
        assert restored, "托盘左键事件饿死，窗口未恢复"

        # 3. 再次隐藏，触发托盘菜单隧道启动
        u.PostMessageW(app_hwnd, WM_CLOSE, 0, 0)
        assert wait_for(lambda: is_hidden_in_tray(app_hwnd)), "再次关闭后窗口未隐藏"
        time.sleep(0.5)
        mid = fire_menu(tray_hwnd, ID_TUNNEL_ACTION, lambda: os.path.exists(marker), "启动 冒烟隧道")
        print(f"[OK] 托盘菜单「启动 冒烟隧道」(id={mid}): fake ssh 已启动")
        assert is_hidden_in_tray(app_hwnd), "启动期间窗口应保持隐藏"

        # 4. 托盘菜单停止隧道：心跳停止增长
        time.sleep(0.5)

        def stopped():
            s1 = os.path.getsize(heartbeat)
            time.sleep(0.4)
            return os.path.getsize(heartbeat) == s1

        mid = fire_menu(tray_hwnd, ID_TUNNEL_ACTION, stopped, "停止 冒烟隧道")
        assert stopped(), "fake ssh 仍在运行，隧道未停止"
        print(f"[OK] 托盘菜单「停止 冒烟隧道」(id={mid}): fake ssh 已终止")

        # 5. 托盘菜单「开机自启」-> 应持久化到配置文件
        mid = fire_menu(
            tray_hwnd,
            ID_AUTOSTART,
            lambda: "autostart = true" in open(cfg_path, encoding="utf-8").read(),
            "开机自启(开)",
        )
        print(f"[OK] 托盘菜单「开机自启」(id={mid}): autostart = true 已写入 config.toml")

        # 恢复 autostart=false 以免污染系统状态
        fire_menu(
            tray_hwnd,
            ID_AUTOSTART,
            lambda: "autostart = false" in open(cfg_path, encoding="utf-8").read(),
            "开机自启(关)",
        )

        # 6. 托盘菜单「退出」-> 进程退出
        mid = fire_menu(
            tray_hwnd,
            ID_QUIT,
            lambda: proc.poll() is not None,
            "退出",
        )
        print(f"[OK] 托盘菜单「退出」(id={mid}): exit_code={proc.poll()}")
        print("[PASS] 全部托盘冒烟项通过")
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        if created_cfg and os.path.exists(cfg_path):
            os.remove(cfg_path)
        elif original_cfg is not None:
            with open(cfg_path, "w", encoding="utf-8") as f:
                f.write(original_cfg)
        shutil.rmtree(fake_bin, ignore_errors=True)


if __name__ == "__main__":
    main()
