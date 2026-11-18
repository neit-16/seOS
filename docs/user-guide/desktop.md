# The desktop

The desktop's wallpaper is a honeycomb in beeswax colours, with cream windows and a dark brown taskbar.

![Desktop with File Manager, Text Editor and Terminal](images/desktop.png)

## Logging in

The login screen asks for the name, then the password (shown as dots). Press Enter after each. The rules of `accounts.md` hold: a wrong name or password gets the same message, and the first login asks for a new password.

![Login screen](images/login.png)

## The taskbar

At the bottom of the screen:
- **▦ Ứng dụng** opens the application menu.
- A button for each open window. Clicking it brings the window to the front, or minimises it if it already has the focus.
- The user's name and the time (UTC).
- **○ Thoát** offers Đăng xuất (log out), Khởi động lại (restart) and Tắt máy (power off; root and the admin group only).

Logging out closes every program of the user and goes back to the login screen.

## Windows

| Action | Mouse | Keyboard |
|---|---|---|
| Bring to the front | Click the window | Alt+Tab (next window) |
| Move | Drag the title bar | |
| Resize | Drag the bottom-right corner | |
| Minimise | – in the title bar | Its taskbar button |
| Close | × in the title bar | Alt+F4 |
| Application menu | ▦ Ứng dụng | Alt+M, then ↑ ↓ Enter |

A program that does not close within 3 seconds shows "không phản hồi: bấm × để buộc tắt" in its title bar; clicking × again ends it.

## Applications

The menu lists `/etc/apps` (one line per application: `name | command | icon`; root may add lines).
- **Terminal:** the shell in a window (`shell.md`). Several can be open; closing one ends its shell.
- **Text Editor:**
  - Mở (Ctrl+O), Lưu (Ctrl+S), Lưu thành, Tìm (Ctrl+F; Enter finds the next match).
  - Ctrl+C / Ctrl+X / Ctrl+V copy, cut and paste the text selected with the mouse.
  - It asks before closing a text that is not saved.
- **File Manager:**
  - Lên (up, Backspace) and Mở (open; a double click or Enter also opens: folders open in place, files in the Text Editor).
  - Thư mục mới (new folder), Đổi tên (rename), Xóa (delete, after asking; Delete key).
  - Sao chép and Dán copy a file and paste it in another folder (Ctrl+C, Ctrl+V).
- **System Info:**
  - The version, uptime, CPU, the RAM used, the network.
  - The processes, refreshed every second. Kết thúc process ends the selected one (your own; root, any).
- **Paint:** draw with the left button, clear with the right one.
