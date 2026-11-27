# ANDROID.md — Tidyr Android: arsitektur dan keputusan

Dokumen kontrak implementasi Android v1. Keputusan D1–D8 dari
`plans/tidyr-android.md` **disetujui** oleh pemilik produk (2026-11-27).
Brief asli (`AGENT-BRIEF-ANDROID.md`) dipertahankan sebagai riwayat; bagian
yang dikoreksi keputusan ini menimpanya.

## Keputusan disetujui

### D1 — Penghapusan media: Trash, bukan hapus permanen
Semua aksi penghapusan media memakai `MediaStore.createTrashRequest(resolver,
uris, true)`. `createDeleteRequest` (hapus permanen) **tidak dipanggil** dari
kode mana pun. Undo memakai `createTrashRequest(..., false)`.

Alasan: `createDeleteRequest` menghapus permanen setelah persetujuan; itu
melanggar invariant keselamatan #1 (tidak ada penghapusan permanen di luar
purge karantina) dan janji reversibility produk.

Konsekuensi: retensi Trash sistem biasanya 30 hari (`DATE_EXPIRES`) tetapi
bukan jaminan mutlak — pengguna/sistem dapat menghapus lebih awal. UI
menampilkan status aktual per item, bukan jaminan. Space reclaim bukan
seketika; pesan UI memakai "ditandai untuk dibersihkan".

### D2 — minSdk 33 (Android 13)
Daftar izin brief (`READ_MEDIA_IMAGES`, `READ_MEDIA_VIDEO`) baru berlaku di
API 33+. Trash API ada sejak API 30, tetapi Android 30–32 butuh
`READ_EXTERNAL_STORAGE` (legacy) untuk membaca media aplikasi lain — itu di
luar daftar izin §5.1 brief.

Keputusan: v1 menarget minSdk 33, targetSdk 36. Android 12L ke bawah di luar
v1. `READ_MEDIA_VISUAL_USER_SELECTED` (API 34+) didukung untuk partial
access.

### D3 — Refactor terbatas tidyr-core diizinkan
Core boleh diubah untuk: (a) identitas sumber bertipe (filesystem /
MediaStore URI / dokumen SAF), (b) pembacaan konten via trait stream agar
hashing bekerja atas content URI, (c) model plan/jurnal yang mengenali URI
dan status persetujuan sistem.

Batas: backend filesystem desktop tetap berfungsi dan lulus seluruh tes
lama; algoritme BLAKE3/dedupe/keeper tidak diubah; invariant tidak dilonggar.
Tidak ada engine keputusan kedua di Kotlin.

### D4 — Batch dan dialog
Batas request untuk target API 36+ adalah 2.000 URI per request.
Tidak ada klaim batas universal 500 URI pada API lama tanpa bukti perangkat.
Batch lebih besar dibagi; jumlah dialog ditampilkan sebelum apply.

Atomicity: tidak dijamin lintas request oleh API. Kesalahan per-item
direkonsiliasi via query `IS_TRASHED` setelah callback; hasil parsial
ditampilkan jujur. Tes all-or-nothing diganti: "penolakan tidak memutasi",
"parsial direkonsiliasi".

Undo juga dapat memunculkan dialog sistem (consent restore).

### D5 — SAF Downloads
`ACTION_OPEN_DOCUMENT_TREE` tidak dapat memberi grant ke root `Download/`
(Android 11+). Untuk sumber Download: pengguna memilih subfolder atau
multi-file selection via `ACTION_OPEN_DOCUMENT` (multi). Untuk Documents:
tree grant penuh. UI menjelaskan batasan ini, bukan mengklaim scan seluruh
Downloads.

### D6 — WhatsApp media
Sumber: MediaStore query dengan filter `RELATIVE_PATH` yang cocok segmen
`Android/media/com.whatsapp/WhatsApp/Media/...`, bukan substring nama file.
File tidak terindeks (`.nomedia`, `.Statuses`): diakses via SAF grant yang
diberikan pengguna, atau dilaporkan "tidak terakses" — bukan hasil kosong
diam-diam.

Copy: "Salinan di folder WhatsApp Sent" (tanpa klaim penerima sudah
menerima).

### D7 — Heuristik last-opened
Tidak ada kolom last-opened di MediaStore. Kategori "video besar tak
tersentuh" memakai `DATE_MODIFIED` (tanggal perubahan) dan diberi label
"video lama/besar berdasarkan tanggal perubahan" di tab Saran, default
tidak dipilih. `IS_FAVORITE` MediaStore dipakai sebagai sinyal; favorit tak
diketahui tidak dianggap bukan-favorit.

### D8 — Retensi Trash dan space reclaim
`DATE_EXPIRES` dibaca bila tersedia dan ditampilkan. Tidak ada janji Undo
setelah purge, uninstall, atau pencabutan izin. Tidak ada klaim "ruang
 langsung bebas".

## Arsitektur

Satu shell Tauri (`src-tauri`), project Android generated di
`src-tauri/gen/android`. Kotlin bridge berada di plugin lokal
`plugins/tauri-plugin-storage-android` (bukan menumpuk `MainActivity`).
Kotlin: query MediaStore → metadata batched → Rust menyusun plan → Kotlin
mengeksekusi request yang disetujui. Semua keputusan di Rust.

`tidyr-core`: identitas sumber, stream hashing, plan, keeper, journal,
validasi. Backend filesystem desktop tidak berubah perilaku.

Updater desktop dan capability dialog dinonaktifkan pada build Android;
Android memakai Play Store untuk pembaruan.

## Matriks dukungan v1

| Versi Android | Status |
|---|---|
| 13 (API 33) | didukung, izin runtime `READ_MEDIA_*` |
| 14 (API 34) | didukung, + partial access |
| 15 (API 35) | didukung |
| 16 (API 36) | didukung, targetSdk |
| 12L dan lama | di luar v1 |

## Catatan SAF: kapan pemindahan diizinkan

`DocumentsContract.moveDocument` mensyaratkan `FLAG_SUPPORTS_MOVE` pada
dokumen, dan `ExternalStorageProvider` (AOSP) hanya mengiklankan flag itu
ketika `file.canWrite()` benar — lihat `includeFile` pada
`packages/ExternalStorageProvider/.../ExternalStorageProvider.java`.

Konsekuensinya:

- Berkas tanpa izin tulis aplikasi (mis. hasil `adb shell cp` sebagai
  `media_rw`) **tidak** dapat dipindah. Tidyr menolaknya dengan pesan yang
  menyebut nama berkas dan nilai `flags`, bukan gagal diam-diam.
- Uji manual harus memakai berkas yang dibuat lewat aplikasi (SAF
  `createDocument`) atau yang memang dapat ditulis pengguna; fixture
  `adb push`/`cp` tidak memenuhi syarat ini.
- Tidak ada fallback copy+delete: itu menghilangkan jaminan reversible, jadi
  lebih aman menolak dan melaporkan penyedia tidak didukung.

## Status verifikasi

Diverifikasi nyata di emulator API 35:

- Izin runtime `READ_MEDIA_IMAGES`/`READ_MEDIA_VIDEO` + partial access:
  dialog sistem muncul, status izin dibaca ulang setelah resume.
- Scan MediaStore, dedupe streaming BLAKE3 lewat file descriptor native, dan
  pembatalan.
- `createTrashRequest(true)` nyata: dialog sistem "Allow Tidyr to move N
  photos to trash?", jurnal `prepared → pending → done`, `expires_at` dicatat.
- Penolakan dialog tidak pernah dicatat sebagai sukses (`not_applied`).
- Manifest APK debug hasil merge: hanya `READ_MEDIA_IMAGES`,
  `READ_MEDIA_VIDEO`, `READ_MEDIA_VISUAL_USER_SELECTED`, `INTERNET`
  (debug saja, lewat manifest `src/debug`). Tidak ada
  `MANAGE_EXTERNAL_STORAGE`, `MANAGE_MEDIA`, `WRITE_EXTERNAL_STORAGE`, atau
  `ACCESS_MEDIA_LOCATION`.

Belum terverifikasi runtime:

- Pemindahan SAF pada perangkat nyata dengan berkas yang dapat ditulis
  aplikasi (fixture emulator dari `adb` tidak memenuhi `file.canWrite()`,
  lihat catatan SAF di atas). Logika otorisasi, retensi, dan pemulihan
  tercakup 8 unit test di `tidyr-core::saf`, tetapi alur native end-to-end
  masih perlu satu sesi manual pada perangkat/berkas milik pengguna.
- Undo media pada perangkat nyata untuk berkas yang sudah di Trash (di
  emulator, `createTrashRequest(false)` belum dijalankan sampai selesai).

## Dependensi rilis Play (di luar kendali agen)

Ini memerlukan tindakan pemilik akun dan tidak dapat dikerjakan dari repo:

| Item | Status |
|---|---|
| Akun developer Play (US$25) | belum |
| Upload key + Play App Signing | belum; jangan commit keystore |
| Privacy policy URL | perlu ditulis & dihosting |
| Data Safety form | perlu diisi (100% lokal, tanpa unggahan) |
| Deklarasi izin foto/video broad access | perlu diajukan & disetujui |
| Closed test 12 tester × 14 hari (akun personal baru) | belum |
| Review Play | belum |

Build AAB dihasilkan tanpa signing; menandatangani dan mengunggah adalah
tindakan pemilik akun, bukan langkah otomatis.

Artefak rilis lokal yang sudah diperiksa:

- `app-universal-release-unsigned.apk`: 8,3 MB, `minSdk 33`, `targetSdk 36`,
  arm64-v8a, tanpa izin terlarang dan **tanpa** `INTERNET`.
- `libtidyr_lib.so` memiliki `p_align = 0x4000` pada semua segmen `LOAD`,
  memenuhi syarat halaman 16 KB untuk Play.

## Rencana kerja
Lihat `plans/tidyr-android.md` (P0–P10). Dokumen ini diperbarui seiring
keputusan baru; riwayat keputusan tidak dihapus.
