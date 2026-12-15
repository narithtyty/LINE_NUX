<div align="center">
  <img src="packaging/line-nux.svg" alt="LINE_NUX Logo" width="96" height="96" />

  <h1>LINE_NUX</h1>
  <p><strong>โปรแกรมแชท LINE Desktop เนทีฟสำหรับ Linux — สร้างด้วย Rust + egui 0.31</strong></p>

  <p>
    <img src="https://img.shields.io/badge/OS-Linux%20.deb%20Only-2563EB?style=for-the-badge&logo=debian&logoColor=white" alt="Linux .deb Only" />
    <img src="https://img.shields.io/badge/Arch-amd64%20(x86__64)-1E293B?style=for-the-badge" alt="amd64" />
    <img src="https://img.shields.io/badge/Stack-Rust%20%2B%20egui%200.31-EA580C?style=for-the-badge&logo=rust&logoColor=white" alt="Rust + egui 0.31" />
    <img src="https://img.shields.io/badge/Version-v0.1.1-16A34A?style=for-the-badge" alt="v0.1.1" />
  </p>

  <p>
    <a href="https://pksofttech.github.io/LINE_NUX/"><strong>หน้าเว็บไซต์โครงการ (GitHub Pages)</strong></a>
    &nbsp;•&nbsp;
    <a href="https://github.com/pksofttech/LINE_NUX/releases/latest"><strong>ดาวน์โหลดไฟล์ .deb ล่าสุด (Releases)</strong></a>
    &nbsp;•&nbsp;
    <a href="#วิธีติดตั้งไฟล์-deb"><strong>วิธีติดตั้งด้วย apt</strong></a>
  </p>
</div>

---

> [!IMPORTANT]
> **รองรับเฉพาะระบบปฏิบัติการ Linux ตระกูล Debian/Ubuntu แบบแพ็กเกจ `.deb` (`amd64`) เท่านั้น**
> โครงการนี้พัฒนาและแพ็กเกจมาเพื่อ Linux ตระกูล Debian/Ubuntu โดยตรง (ไม่รองรับ Windows, macOS, RPM, Snap หรือ Flatpak)

> [!WARNING]
> **Unofficial Client Notice:** `LINE_NUX` เป็นไคลเอนต์แบบไม่เป็นทางการที่เชื่อมต่อผ่านไลบรารี `line-rs` เพื่อการศึกษาและการใช้งานบนเดสก์ท็อป Linux แนะนำให้ทดลองใช้งานกับบัญชีทดสอบเพื่อความปลอดภัยของบัญชีหลักของคุณ

---

## ฟีเจอร์เด่น

- **เนทีฟ 100% ด้วย Rust + `egui 0.31`**
  ไม่ใช้ Electron หรือ WebView ทำให้กินหน่วยความจำ (RAM) น้อย เปิดโปรแกรมเร็ว และไฟล์แพ็กเกจ `.deb` มีขนาดเพียง ~11 MB
- **เข้าสู่ระบบด้วย QR Code พร้อมความปลอดภัย**
  ล็อกอินผ่าน QR Code + ยืนยันรหัส PIN บนมือถือ รองรับการเข้ารหัสแบบ **Letter Sealing (E2EE)** และกำหนดสิทธิ์ไฟล์เซสชันเป็น `0o600` บน Linux โดยอัตโนมัติ
- **ส่วนติดต่อผู้ใช้สไตล์ Modern Desktop Messenger**
  - แถบนำทางด้านข้าง (Navigation Rail)
  - รายการห้องแชทที่ปรับความกว้างได้พร้อมจดจำขนาดอัตโนมัติ
  - แถบกรองห้องแชท (`ทั้งหมด` / `ยังไม่อ่าน` / `ส่วนตัว` / `กลุ่ม`)
  - **Multi-Tab Chat** เปิดหลายห้องแชทพร้อมกัน (`Ctrl+Tab`, `Ctrl+W`, ปักหมุดแท็บ และลากวางด้วยเมาส์เพื่อจัดเรียงลำดับแท็บ)
  - **Quick Switcher (`Ctrl+K`)** สลับห้องแชทได้อย่างรวดเร็ว
  - ค้นหาข้อความภายในห้องแชท และแผงข้อมูลห้องแชทพร้อมแกลเลอรีสื่อ (รูปภาพ/ไฟล์/วิดีโอ)
- **รองรับข้อความและสื่อหลากหลายประเภท**
  - ข้อความ + อีโมจิสีจริงจากระบบ (`NotoColorEmoji.ttf` ผ่าน `swash`) และหน้าต่าง Emoji Picker
  - สติกเกอร์ชุดมาตรฐานและชุดที่บัญชีเป็นเจ้าของ (ดึงข้อมูลผ่าน `ShopService`)
  - รูปภาพพร้อมหน้าต่างพรีวิว (ซูม/บันทึก), วางรูปภาพจาก Clipboard (`Ctrl+V`) และครอปแคปหน้าจอส่งทันที (`Ctrl+Shift+S` ผ่าน XDG Desktop Portal `ashpd`)
  - ไฟล์แนบ, วิดีโอ, เสียง, พิกัดแผนที่, **Flex Message**, ประวัติการโทร และรายชื่อผู้ติดต่อ
- **พิมพ์ภาษาไทยลื่นไหล & ค้นหาข้อความในเครื่อง**
  - รองรับการพิมพ์ภาษาไทยต่อเนื่องบน Linux ทั้ง **Wayland** (รวมโปรโตคอล `zwp_text_input_v3` + IBus) และ **X11**
  - ค้นหาประวัติข้อความในเครื่องได้อย่างรวดเร็วด้วย **SQLite FTS5** (`rusqlite` bundled)
- **ปรับแต่งหน้าตาได้ครบถ้วน**
  - ธีม `สว่าง / มืด / ตามระบบ`
  - เลือกสี Accent, ปรับขนาดตัวอักษร, ปรับความหนาแน่นหน้าจอ (Density) และหน้าตั้งค่า 8 หมวดหมู่พร้อมบันทึกค่าถาวร

---

## ความต้องการของระบบ (Linux `.deb` Only)

| รายการ | รายละเอียด |
| --- | --- |
| **ระบบปฏิบัติการที่รองรับ** | `Ubuntu 24.04 LTS+`, `Debian 12/13+`, `Zorin OS 18+`, `Linux Mint 22+`, `Pop!_OS` |
| **สถาปัตยกรรม (Architecture)** | `amd64` (`x86_64`) |
| **รูปแบบการติดตั้ง** | แพ็กเกจ `.deb` (`line-nux_0.1.1_amd64.deb`, ~11 MB) |
| **Runtime `Depends`** | `libc6 (>= 2.39)`, `libgcc-s1 (>= 4.2)` |
| **แพ็กเกจแนะนำ (`Recommends`)** | `fonts-noto-core`, `fonts-noto-color-emoji`, `xdg-desktop-portal`, `wl-clipboard` (Wayland) หรือ `xclip` (X11) |

---

## วิธีติดตั้งไฟล์ `.deb`

### 1. ดาวน์โหลดและติดตั้งด้วย `apt`

ดาวน์โหลดไฟล์ `line-nux_0.1.1_amd64.deb` จากหน้า [GitHub Releases](https://github.com/pksofttech/LINE_NUX/releases/latest) แล้วติดตั้งผ่าน Terminal:

```bash
sudo apt install ./line-nux_0.1.1_amd64.deb
```

> แนะนำให้ติดตั้งแพ็กเกจฟอนต์และเครื่องมือช่วยของ Linux เพื่อให้แสดงภาษาไทย อีโมจิสี การวางรูปจากคลิปบอร์ด และแคปหน้าจอได้สมบูรณ์:
>
> ```bash
> sudo apt install fonts-noto-core fonts-noto-color-emoji xdg-desktop-portal wl-clipboard xclip
> ```

### 2. การเปิดใช้งานและโหมดทดลอง

- เปิดจากเมนูแอปพลิเคชัน (**LINE_NUX**) หรือรันจาก Terminal:
  ```bash
  line-nux
  ```
- ทดลองใช้งาน UI แบบออฟไลน์โดยไม่ต้องเข้าสู่ระบบบัญชีจริง (Mock Mode):
  ```bash
  line-nux --mock
  ```

### 3. การถอนการติดตั้ง

```bash
sudo apt remove line-nux
```

---

## วิธีคอมไพล์เป็นไฟล์ `.deb` เองจาก Source Code

### เครื่องมือที่ต้องมี

- Rust toolchain (`rustc`, `cargo`)
- เครื่องมือสร้างแพ็กเกจ Debian (`dpkg-deb` / `dpkg-dev`)

### ขั้นตอนการสร้างแพ็กเกจ `.deb`

```bash
git clone https://github.com/pksofttech/LINE_NUX.git
cd LINE_NUX
./packaging/build-deb.sh
```

เมื่อคอมไพล์และแพ็กเกจเสร็จสิ้น ไฟล์ `.deb` จะถูกสร้างไว้ที่:

```text
target/debian/line-nux_0.1.1_amd64.deb
```

สามารถติดตั้งไฟล์ที่สร้างเองได้ทันทีด้วยคำสั่ง `sudo apt install ./target/debian/line-nux_0.1.1_amd64.deb`

---

## คีย์ลัด (Keyboard Shortcuts)

| คีย์ลัด | การทำงาน |
| --- | --- |
| `Ctrl+K` | เปิด Quick Switcher เพื่อค้นหาและสลับห้องแชทอย่างรวดเร็ว |
| `Ctrl+F` | โฟกัสช่องค้นหาแชทและข้อความทั้งหมด (SQLite FTS5) |
| `Ctrl+Tab` | สลับไปยังแท็บแชทถัดไป |
| `Ctrl+Shift+Tab` | สลับไปยังแท็บแชทก่อนหน้า |
| `Ctrl+W` | ปิดแท็บห้องแชทปัจจุบัน |
| `Alt+↑` / `Alt+↓` | เลื่อนเลือกห้องแชทก่อนหน้า / ถัดไปในรายการ |
| `Ctrl+Shift+S` | ครอปแคปหน้าจอเพื่อส่งรูปภาพในห้องแชท |
| `Ctrl+V` | วางรูปภาพหรือข้อความจาก Clipboard ลงช่องแชท |
| `Enter` | ส่งข้อความ |
| `Shift+Enter` | ขึ้นบรรทัดใหม่ในช่องพิมพ์ข้อความ |
| `Esc` | ปิดหน้าต่างย่อย / ยกเลิกการค้นหาหรือโหมดพรีวิว |

---

## ตำแหน่งไฟล์ข้อมูลบน Linux (XDG Base Directory)

`LINE_NUX` จัดเก็บข้อมูลตามมาตรฐาน XDG Base Directory Specification บน Linux:

| ประเภทข้อมูล | ตำแหน่งโฟลเดอร์ |
| --- | --- |
| **ข้อมูลแอป ฐานข้อมูล SQLite และเซสชัน (`0o600`)** | `~/.local/share/line-nux/` |
| **แคชรูปภาพ สติกเกอร์ และสื่อที่ดาวน์โหลด** | `~/.cache/line-nux/` |
| **ไฟล์ตั้งค่าโปรแกรม (ธีม ฟอนต์ Layout ฯลฯ)** | `~/.config/line-nux/` |

---

## การเผยแพร่หน้าเว็บ GitHub Pages (`docs/`)

โฟลเดอร์ `docs/` ใน Repository นี้บรรจุหน้าเว็บแนะนำโครงการสำหรับเผยแพร่ผ่าน **GitHub Pages** (`https://pksofttech.github.io/LINE_NUX/`):

1. เปิด Repository บน GitHub ไปที่ **Settings → Pages**
2. ใต้หัวข้อ **Build and deployment** เลือก Source เป็น **Deploy from a branch**
3. เลือก Branch เป็น **`main`** และ Folder เป็น **`/docs`** จากนั้นกด **Save**
4. รอระบบ Deploy สักครู่ แล้วเข้าใช้งานได้ที่ `https://pksofttech.github.io/LINE_NUX/`
