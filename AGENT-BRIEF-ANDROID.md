# Brief Agent: Tidyr untuk Android

> **Untuk**: Agent yang akan membangun aplikasi Android Tidyr dari nol sampai siap Play Store.
> **Sumber kebenaran**: repo `baniputrabangsawan/Tidyr` (branch `main`). Website promosi ada di repo terpisah `TidyrWeb`.
> **Status dokumen**: lengkap dan mengikat. Kalau ada konflik antara dokumen ini dan kode yang ada, tanyakan — jangan asumsi.

---

## 1. Misi

Membangun **Tidyr Android**: aplikasi yang membantu pengguna HP membersihkan foto dan file sampah — terutama **media WhatsApp yang menumpuk** dan **duplikat** — tanpa memilih satu-satu, tanpa takut kehilangan file, dan **tanpa izin penyimpanan berlebihan**.

Masalah pengguna yang dijawab (kata pengguna produk, bukan asumsi):

> "Saya mau hapus foto tapi sangat banyak dan harus memilih satu-satu lagi."

Jawabannya bukan auto-delete, melainkan: **deteksi otomatis → rencana yang bisa ditinjau → satu konfirmasi sistem → bisa diurungkan**. Ini filosofi yang sudah terbukti di Tidyr desktop dan HARUS dipertahankan di Android.

### Non-goals (dilarang dibangun di fase ini)

- ❌ Auto-delete tanpa review. Tidak pernah. Tidak dalam mode apa pun.
- ❌ `MANAGE_EXTERNAL_STORAGE` / "All files access". Tidak akan lolos review Play untuk aplikasi ini.
- ❌ Cloud processing, OCR, folder watching latar belakang.
- ❌ Fitur baru desktop yang tidak diminta.

---

## 2. Konteks kode yang ada (WAJIB dibaca dulu)

Repo `Tidyr` sudah berisi aplikasi desktop yang berjalan. Strukturnya:

```
tidyr/
├── crates/
│   ├── tidyr-core/     ← SEMUA business logic (Rust, tanpa UI/Tauri)
│   └── tidyr-cli/      ← CLI wrapper
├── src-tauri/          ← Tauri shell desktop (thin glue)
│   ├── capabilities/main-capability.json
│   └── tauri.conf.json
└── ui/                 ← Svelte 5 + Vite frontend
```

### 2.1 `tidyr-core` — aset terpenting, gunakan ulang sebisa mungkin

Modul: `scan`, `plan`, `dedupe`, `keeper`, `apply`, `quarantine`, `journal`, `rules`, `safety`, `cache`, `classify`, `error`.

**Enam invariant keselamatan yang ditegakkan di core** (dari `docs/SAFETY.md`, ditegakkan lewat test, bukan konvensi):

1. Tidak ada penghapusan permanen kecuali purge quarantine setelah retensi.
2. Setiap grup duplikat menyisakan minimal satu file (keeper invariant).
3. Tidak ada aksi yang menimpa file yang sudah ada.
4. Semua operasi dijurnal sebelum eksekusi dan reversible.
5. Dry-run adalah default: scan/plan hanya membaca.
6. Tanpa akses jaringan (update check ada di shell Tauri, bukan core).

**Tipe rencana yang sudah ada** (`plan.rs`):

```rust
pub enum Action {
    Move { from: PathBuf, to: PathBuf },
    Quarantine { path: PathBuf, reason: String },
    DeleteEmptyDir { path: PathBuf },
}
pub struct Plan { root, actions, dup_groups, summary, … }
pub struct PlanAction { id, action, category, reason, … }  // reason = Bahasa Indonesia
```

### 2.2 Pola shell Tauri desktop yang harus ditiru

`src-tauri/src/lib.rs`: "thin glue over tidyr-core. No business logic here." Kerja panjang di background thread, progress via event (`tidyr://scan-progress`, `tidyr://apply-progress`), pembatalan kooperatif lewat `CancelFlag` shared state. **Ikuti pola ini di Android.**

### 2.3 Capabilities desktop saat ini

```json
{ "permissions": ["core:default", "dialog:allow-open", "updater:default"] }
```
Minimal. Jaga tetap minimal di Android.

### 2.4 UI desktop

Svelte 5 + Vite, semua teks user-facing **Bahasa Indonesia** di `ui/src/lib/i18n/id.ts`. Bahasa kode/komentar: Inggris. **Pertahankan konvensi ini.**

---

## 3. Arsitektur target Android

```
┌─ Android app (Tauri 2 + Kotlin bridge) ──────────────────────┐
│                                                              │
│  Sumber data (TANPA izin berat):                             │
│   • SAF (Storage Access Framework)  → folder pilihan user    │
│   • MediaStore query                → foto/video/screenshot  │
│   • Path Android/media/com.whatsapp → media WhatsApp         │
│     (dibaca tanpa izin khusus di Android 11+)                │
│                                                              │
│  ┌──────── tidyr-core (Rust, hampir tak berubah) ─────────┐  │
│  │ scan → plan → dedupe(BLAKE3) → keeper → journal model  │  │
│  └────────────────────────────────────────────────────────┘  │
│                                                              │
│  Eksekusi (platform-specific, di Kotlin bridge):             │
│   • Move/organize  → SAF (DocumentsProvider)                 │
│   • Delete media   → MediaStore.createDeleteRequest(uris)    │
│     → SATU dialog sistem untuk seluruh batch                 │
│   • Undo           → Trash sistem (30 hari) untuk media;     │
│     folder quarantine Tidyr untuk file SAF                   │
└──────────────────────────────────────────────────────────────┘
```

### 3.1 Keputusan arsitektural yang mengikat

| # | Keputusan | Alasan |
|---|---|---|
| A1 | **`tidyr-core` tidak diubah untuk Android v1**, kecuali trait abstraksi I/O yang memang sudah ada | Core sudah invariant-safe dan testable; risiko terendah |
| A2 | **Scan Android = MediaStore-first**, bukan filesystem walk | MediaStore adalah sumber kebenaran galeri; filesystem walk butuh izin berat |
| A3 | **Penghapusan media hanya via `MediaStore.createDeleteRequest`** | Tanpa izin; sistem yang menghapus; masuk Trash 30 hari = reversible by design |
| A4 | **Tidak ada `MANAGE_EXTERNAL_STORAGE`, tidak ada `MANAGE_MEDIA`** | Play policy; dan tidak dibutuhkan untuk use case inti |
| A5 | **WhatsApp media dibaca via path `Android/media/com.whatsapp/`** (Android 11+), dikueri lewat MediaStore bila terindeks | Tidak butuh izin khusus |
| A6 | **Plan → review → apply** alur sama persis dengan desktop | Identitas produk |
| A7 | **Bahasa UI: Indonesia**; kode: Inggris | Konsistensi dengan desktop |
| A8 | **Journal tetap wajib sebelum eksekusi** | Invariant #4; untuk media, journal mencatat `media_store_id` + checksum, bukan path saja |

---

## 4. Spesifikasi fitur v1 (MVP)

### 4.1 Sumber scan

| Sumber | Akses | Prioritas |
|---|---|---|
| MediaStore: semua gambar + video | `READ_MEDIA_IMAGES` + `READ_MEDIA_VIDEO` (runtime) | Wajib v1 |
| Folder `Screenshots/` | `MediaStore.RELATIVE_PATH LIKE '%Screenshots%'` | Wajib v1 |
| WhatsApp Media | Path `Android/media/com.whatsapp/WhatsApp/Media/` (subfolder: `WhatsApp Images`, `WhatsApp Video`, `WhatsApp Stickers`, `Statuses`) | Wajib v1 |
| Download/ + Documents/ | SAF picker (user memilih) | Wajib v1 |
| WhatsApp Database / lainnya | — | Di luar v1 |

### 4.2 Kategori deteksi (deterministik dulu!)

**Wajib v1:**

1. **Duplikat persis** — BLAKE3 (sudah ada di core). Grup + keeper recommendation + alasan Indonesia. Sisakan kualitas tertinggi (dimensi/ukuran) sebagai default keeper.
2. **Screenshot tua** — `RELATIVE_PATH` mengandung `Screenshots/` DAN `DATE_MODIFIED` < (now − N hari). N = pilihan user (default 30). Ini aturan user, bukan keputusan app.
3. **Media WhatsApp Sent** — path `…/WhatsApp Images/Sent` dan `…/WhatsApp Video/Sent`: salinan lokal foto yang sudah terkirim. **Default MATI** (opsi user). Alasan harus jelas: "Salinan lokal foto yang sudah terkirim ke penerima."
4. **Media WhatsApp yang tidak dibuka** — file `WhatsApp Video` yang `DATE_MODIFIED` lama + tidak ada di favorit. Heuristik; tampilkan di tab terpisah "Saran".
5. **Video besar tak tersentuh** — size > threshold user + umur > threshold user. Tab "Saran".

**Fase 2 (JANGAN dibangun di v1, tapi siapkan arsitekturnya):**

6. **Duplikat visual (pHash/dHash)** — downscale → grayscale → DCT → Hamming distance. Threshold user-adjustable. *Catatan: website saat ini menyatakan perceptual hash "sengaja tidak disertakan" — copy itu harus diupdate per-platform saat fitur ini rilis.*
7. **Foto buram** — variance of Laplacian. Tab "Saran" saja.

### 4.3 Aturan user (bukan keputusan app)

Semua kategori heuristik harus punya **saklar user + parameter**:

```
┌─ Aturan Pembersihan ─────────────────────────────┐
│ ☑ Duplikat persis — sisakan kualitas tertinggi   │  ← default ON
│ ☑ Screenshot lebih tua dari [30] hari            │  ← default ON
│ ☐ Media WhatsApp "Sent" (sudah terkirim)         │  ← default OFF
│ ☐ Video besar (> [100] MB, tak dibuka [90] hari) │  ← default OFF
│ ☐ Foto mirip (fase 2)                            │  ← default OFF
└──────────────────────────────────────────────────┘
```

### 4.4 Alur layar (sama dengan desktop, ditata ulang untuk mobile)

```
Beranda → [Pindai] → Memindai → Rencana (tab: Duplikat | Screenshot | WhatsApp | Saran)
        → Tinjau (ubah keeper, centang per item, alasan terlihat)
        → [Terapkan] → Konfirmasi ringkas
        → createDeleteRequest(uris) → DIALOG SISTEM → Selesai (Trash 30 hari)
        → Jurnal → bisa Urungkan (via Trash restore / quarantine restore)
```

### 4.5 Eksekusi & reversibility

| Aksi | Mekanisme | Undo |
|---|---|---|
| Delete media (WhatsApp, screenshot, duplikat) | `createDeleteRequest` (batch URI, satu dialog) | Trash sistem 30 hari |
| Move/organize (Download/Documents via SAF) | `DocumentsProvider` createDocument/moveDocument | Restore dari journal |
| Empty dir | `File.delete()` hanya jika kosong (sama seperti desktop) | Recreate di journal |

**Invariant #4 (journal) tetap berlaku**: sebelum batch `createDeleteRequest`, journal menyimpan `media_id`, checksum, ukuran, path relatif. Kalau app crash mid-apply, layar pembuka menawarkan rollback seperti desktop.

### 4.6 Performance budget (wajib dites)

- Scan 10.000 media: < 30 detik di perangkat kelas Snapdragon 6xx, dengan progress per-fase dan **bisa dibatalkan**.
- Hash BLAKE3: streaming, tidak boleh memuat file utuh di memori (file WhatsApp video bisa ratusan MB).
- Scan/apply di background thread; UI tidak pernah block.
- Battery: tidak ada wake lock kecuali saat scan aktif; tidak ada background scan.

---

## 5. Persetujuan & kebijakan (Play Store)

### 5.1 Izin yang boleh dipakai (daftar final)

```xml
<uses-permission android:name="android.permission.READ_MEDIA_IMAGES" />
<uses-permission android:name="android.permission.READ_MEDIA_VIDEO" />
<!-- TIDAK ADA: MANAGE_EXTERNAL_STORAGE, MANAGE_MEDIA, WRITE_EXTERNAL_STORAGE (API 30+) -->
```

`READ_MEDIA_VISUAL_USER_SELECTED` (API 34+) opsional — dukung partial access dengan anggun.

### 5.2 Persiapan Play Store

| Item | Catatan |
|---|---|
| Akun developer | US$25 sekali bayar |
| Privacy policy URL | Wajib; jujur: "100% lokal, tanpa jaringan kecuali cek update opsional" |
| Data Safety form | Deklarasikan: tidak mengumpulkan data; file hanya diakses lokal |
| Target SDK | API level terbaru yang diwajibkan Play saat submit |
| AAB (bukan APK) | Wajib Play |
| Signing | Upload key + App Signing by Play; simpan keystore AMAN, jangan commit |
| Review pertama | Biasanya beberapa hari; tanpa izin berat = risiko penolakan rendah |

### 5.3 Copy produk yang HARUS dijaga kejujurannya

- Jangan klaim "hapus otomatis tanpa sentuh" — alurnya review + 1 konfirmasi sistem.
- Jangan klaim "AI pilih foto terbaik" — deteksinya deterministik + aturan user.
- Fitur pHash belum ada di v1 → tidak boleh diiklankan.

---

## 6. Struktur repo target

Dibangun di repo `Tidyr` yang sama, sebagai target Android:

```
tidyr/
├── crates/tidyr-core/          ← (hampir) tidak disentuh
├── src-tauri/                  ← desktop tetap jalan
├── src-tauri-mobile/           ← ATAU: gen android di dalam src-tauri (pilih salah satu, konsisten)
│   └── gen/android/
│       ├── app/
│       │   ├── src/main/java/id/tidyr/app/
│       │   │   ├── MainActivity.kt          (Tauri generated)
│       │   │   ├── MediaBridge.kt           (MediaStore query + createDeleteRequest)
│       │   │   ├── SafBridge.kt             (SAF pick + move)
│       │   │   └── WhaPaths.kt              (konstanta path WhatsApp, testable)
│       │   └── AndroidManifest.xml
│       └── build.gradle.kts
├── ui/                         ← Svelte 5, DIPAKAI ULANG; tambah adapter platform
│   └── src/lib/platform/android.ts
└── docs/
    └── ANDROID.md              ← arsitektur + keputusan (update dokumen ini saat berkembang)
```

**Prinsip**: Kotlin bridge TIPIS. Semua logika keputusan tetap di Rust/core. Kotlin hanya: query MediaStore → kirim metadata ke Rust → Rust menyusun Plan → Kotlin mengeksekusi aksi yang disetujui.

---

## 7. Rencana kerja bertahap

### Fase 0 — Riset & scaffold (1 hari)
- [ ] `rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android i686-linux-android`
- [ ] Install Android SDK + NDK; `tauri android init`
- [ ] `cargo ndk` build core untuk 4 ABI
- [ ] Verifikasi: shell Android memuat UI Svelte yang ada, event progress sampai ke frontend
- **Exit criteria**: `tauri android dev` jalan di emulator, UI desktop tampil (walau belum berguna).

### Fase 1 — MediaBridge (2–3 hari)
- [ ] `MediaBridge.kt`: query MediaStore (images+video), kolom: `_ID`, `DISPLAY_NAME`, `RELATIVE_PATH`, `SIZE`, `DATE_MODIFIED`, `MIME_TYPE`
- [ ] Stream metadata ke Rust (serde-compatible, batched, tidak load semua di memori)
- [ ] Rust: adapter `scan` yang menerima metadata MediaStore (bukan filesystem)
- [ ] Plan tetap pure function — invariant #5 terjaga
- **Exit criteria**: scan 10k media < 30s, progress event jalan, cancel bekerja.

### Fase 2 — Dedupe & plan UI (2–3 hari)
- [ ] BLAKE3 streaming dari content URI (ContentResolver openInputStream)
- [ ] Grup duplikat + keeper default (kualitas tertinggi)
- [ ] UI: Rencana dengan tab, alasan Indonesia per aksi, ubah keeper, toggle per item
- **Exit criteria**: plan tampil lengkap dan benar; tidak ada aksi dieksekusi.

### Fase 3 — Eksekusi (2 hari)
- [ ] `createDeleteRequest(uris)` batch + satu dialog
- [ ] Journal before-execute (media_id + checksum)
- [ ] Hasil dialog (allow/deny) diteruskan ke Rust; status update
- [ ] Trash restore di-expose sebagai "Urungkan"
- **Exit criteria**: hapus 100 file = 1 dialog; undo via Trash terverifikasi; crash mid-apply → rollback ditawarkan.

### Fase 4 — WhatsApp & aturan (2 hari)
- [ ] Scan path WhatsApp (tanpa izin khusus)
- [ ] Aturan user (screenshot umur, Sent, video besar) dengan default aman
- [ ] Tab "Saran" terpisah dari tab deterministik
- **Exit criteria**: semua aturan bisa dimatikan user; tidak ada saran heuristik di rencana default.

### Fase 5 — Play Store (2–3 hari + review)
- [ ] AAB, signing, privacy policy, Data Safety form
- [ ] Internal testing track dulu → production
- [ ] Screenshot + listing Bahasa Indonesia
- **Exit criteria**: approved & published.

**Total realistis: ~10–12 hari kerja fokus untuk rilis Play.**

---

## 8. Test plan (wajib, sejalan dengan SAFETY.md)

| Test | Menegakkan |
|---|---|
| Keeper invariant di data MediaStore nyata | Invariant #2 |
| Batch delete 1000 URI → 1 dialog, semua terhapus ATAU semua ditolak (tidak setengah) | Atomicity |
| Journal sebelum eksekusi; crash mid-apply → rollback ditawarkan | Invariant #4 |
| Tidak ada `MANAGE_EXTERNAL_STORAGE` di manifest final | Kebijakan |
| WhatsApp path di Android 11/13/14 sama hasilnya | Kompatibilitas |
| Screenshot: file di `Screenshots/` klasik & `Pictures/Screenshots` terdeteksi | Edge case |
| File dengan nama aneh (emoji, spasi ganda, unicode) tidak merusak journal | Edge case |
| Storage penuh saat apply → error jelas, tidak korup | Robustness |
| `createDeleteRequest` untuk file yang sudah dihapus user → ditangani anggun | Edge case |

---

## 9. Definisi Selesai (v1 Android)

- [ ] APK/AAB terpasang di Android 8+ (minSdk 26), target API terbaru
- [ ] Scan MediaStore + WhatsApp tanpa izin berat
- [ ] Plan → review → 1 konfirmasi sistem → Trash
- [ ] Journal + rollback crash recovery bekerja
- [ ] Semua invariant SAFETY.md terjaga dan teruji di Android
- [ ] Bahasa Indonesia penuh; kode Inggris
- [ ] Tanpa `MANAGE_EXTERNAL_STORAGE`
- [ ] AAB lolos review Play
- [ ] Website `TidyrWeb` diperbarui: bagian unduhan menampilkan Android; copy "Di Luar Lingkup" disesuaikan per-platform bila pHash masuk

---

## 10. Risiko & mitigasi

| Risiko | Mitigasi |
|---|---|
| `createDeleteRequest` crash pada batch besar (issue tracker Google 202984438) | Chunk 500 URI per request; test dengan 5.000 file |
| WhatsApp mengubah struktur path | Konstanta di `WhaPaths.kt` + deteksi fallback via MediaStore `RELATIVE_PATH` |
| Tauri Android masih muda (edge cases plugin) | Plugin desktop (updater) dinonaktifkan di Android v1; hanya core + bridge |
| Review Play menolak karena "file cleaner" | Tanpa izin berat + privacy jujur + use case jelas (duplikat/screenshot), bukan "booster" |
| User takut aplikasi hapus foto | Tampilkan Trash 30 hari sebagai jaring pengaman di UI; jangan pernah hapus permanen |

---

## 11. Instruksi terakhir untuk Agent

1. **Baca dulu**: `tidyr/docs/SAFETY.md`, `tidyr/crates/tidyr-core/src/lib.rs` (header invariant), `tidyr/src-tauri/src/lib.rs` (pola shell), `tidyr/PROJECT_EXPLANATION.md`.
2. **Jangan ubah `tidyr-core`** kecuali trait abstraksi I/O yang memang dirancang untuk itu. Kalau merasa perlu mengubah invariant — berhenti, tanyakan.
3. **Jangan tambahkan izin** di luar daftar §5.1. Kalau fitur butuh izin lain, eskalasi.
4. **Jangan pernah** membuat jalur delete permanen di Kotlin. Semua delete lewat `createDeleteRequest` (media) atau quarantine Tidyr (file).
5. **Semua teks user** Bahasa Indonesia, konsisten dengan `ui/src/lib/i18n/id.ts`.
6. **Commit kecil, jelas, sering.** Test mengikuti pola desktop (unit + acceptance).
7. **Kalau ragu antara dua pilihan desain**: pilih yang lebih aman untuk data user, lalu catat keputusannya di `docs/ANDROID.md`.
