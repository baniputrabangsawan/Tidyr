# Rencana pembangunan Tidyr Android v1

Status: rencana untuk ditinjau, bukan persetujuan perubahan brief atau perintah implementasi.
Sumber: `AGENT-BRIEF-ANDROID.md`, kode lokal, dan dokumentasi resmi pada bagian Referensi.
Tidak ada kode aplikasi, izin, SDK, signing, atau konfigurasi desktop yang diubah saat menyusun rencana ini.

## 1. Sasaran dan batasan

Bangun alur lokal **pindai → rencana → tinjau → persetujuan sistem → hasil → urungkan** memakai Tauri 2, Svelte 5, Rust, dan bridge Kotlin tipis.

Cakupan v1 tetap seluruh brief: gambar/video MediaStore, screenshot lama, media WhatsApp yang dapat diakses, duplikat BLAKE3, aturan pengguna, Download/Documents melalui SAF, organisasi file, karantina, jurnal, dan pemulihan crash. Pilih folder manual tetap tersedia. Tidak membangun pHash, deteksi buram, cloud processing, OCR, watcher, atau penghapusan tanpa review.

Enam invariant `tidyr/docs/SAFETY.md` tetap menjadi kontrak. Tidak ada izin `MANAGE_EXTERNAL_STORAGE` atau `MANAGE_MEDIA`; izin tambahan lain memerlukan persetujuan eksplisit. Tidak push, publish, atau mengubah repo `TidyrWeb` dalam pekerjaan perencanaan ini.

## 2. Temuan repo yang menentukan desain

- `tidyr-core` bebas UI/Tauri tetapi **belum bebas filesystem**. `scan::FileEntry.path`, `plan::Action`, dan `Plan.root` memakai `PathBuf`; fungsi hash membuka `File::open(path)`.
- Tidak ditemukan deklarasi trait I/O dalam `tidyr/crates/tidyr-core/src`. Jadi pengecualian A1 tentang trait yang sudah ada belum dapat dipakai.
- `journal::record_before` menyimpan `Action` desktop. Identitas URI, status menunggu persetujuan sistem, dan hasil yang belum diketahui belum dimodelkan.
- Kategori sekarang adalah `Duplikat`, `Rapikan`, `Installer`, `FolderKosong`, bukan kategori Android. Enum `Action` juga memiliki `Rename`, yang tidak dicantumkan contoh brief.
- Shell sudah memiliki mobile entry point, tetapi updater didaftarkan tanpa pembatas platform. Cargo dan konfigurasi Tauri juga masih membawa updater desktop.
- Sumber penjelasan proyek berada di `PROJECT_EXPLANATION.md` pada root repo, bukan `tidyr/PROJECT_EXPLANATION.md` seperti instruksi brief.

Implikasi: URI tidak boleh dipalsukan menjadi path agar bisa memasuki executor desktop. Kompilasi core untuk Android saja belum menghasilkan scan/apply MediaStore yang aman.

## 3. Gerbang keputusan sebelum menulis implementasi

Rekomendasi berikut **belum disetujui**. Karena brief mengikat, perubahan kontraknya harus dikonfirmasi dahulu.

| ID | Konflik/risiko | Rekomendasi untuk persetujuan |
|---|---|---|
| D1 | `createDeleteRequest` menghapus permanen; bukan Trash. Bertentangan dengan A3, §4.5, §7, dan invariant keselamatan. | Ganti seluruh aksi media menjadi `createTrashRequest(resolver, uris, true)`; Undo memakai `false`. Jangan menyediakan jalur `createDeleteRequest`. [R1] |
| D2 | Trash API tersedia mulai API 30. Izin `READ_MEDIA_*` berlaku mulai API 33; Android 12L ke bawah membutuhkan `READ_EXTERNAL_STORAGE` untuk membaca media aplikasi lain. minSdk 26 + daftar izin final tidak memenuhi fitur yang diminta. | Pilihan utama: v1 minSdk 33, tetap memakai daftar izin brief dan partial access API 34+. Alternatif: minSdk 30 dengan persetujuan tambahan `READ_EXTERNAL_STORAGE` dibatasi `maxSdkVersion=32`. Mempertahankan minSdk 26 memerlukan rancangan legacy terpisah; jangan mengklaim fitur identik. [R1, R3] |
| D3 | Core dilarang berubah, tetapi trait I/O yang diperlukan belum ada dan model aksi/jurnal masih path-only. | Izinkan refactor terbatas core untuk identitas sumber, pembacaan stream, serta model plan/jurnal yang mengenali URI. Pertahankan backend desktop, algoritme BLAKE3, dan invariant; tidak membuat engine keputusan kedua di Kotlin. Tinjau kontrak sebelum implementasi. |
| D4 | Janji satu dialog untuk semua ukuran batch bertentangan dengan chunk 500 URI. Untuk target API 36+, request dibatasi 2.000 URI. API tidak menjanjikan transaksi atomik lintas MediaStore, SAF, atau beberapa request. | Satu dialog per batch yang didukung; batch lebih besar dibagi dan jumlah dialog ditampilkan sebelum apply. Ubah tes all-or-nothing menjadi penolakan tanpa mutasi dan rekonsiliasi status per item, termasuk hasil parsial. Undo juga dapat meminta persetujuan sistem. [R1] |
| D5 | SAF tidak dapat memberi tree grant ke root `Download/` pada Android 11+. | Untuk Downloads, tawarkan pilihan banyak file atau subfolder yang dapat diberikan akses; untuk Documents gunakan tree grant. Nyatakan cakupan yang benar, bukan janji scan seluruh Downloads. Penggantian UX ini perlu persetujuan. [R4] |
| D6 | Path WhatsApp tidak memberikan izin dengan sendirinya; `.nomedia`, `.Statuses`, provider, dan partial access dapat membatasi hasil. `Sent` juga bukan bukti penerima sudah menerima foto. | MediaStore-first dengan izin pengguna; SAF manual untuk folder yang dapat diberikan akses. Tampilkan cakupan/tidak dapat diakses, bukan hasil kosong palsu. Copy: “Salinan di folder WhatsApp Sent”, tanpa klaim pengiriman terverifikasi. [R2, R3, R4] |
| D7 | `DATE_MODIFIED` bukan waktu terakhir dibuka. Favorit MediaStore juga bukan bukti seluruh favorit di semua aplikasi galeri. | Ubah klaim menjadi “video lama/besar berdasarkan tanggal perubahan”; tetap tab Saran, default tidak dipilih. Favorit tak diketahui tidak dianggap pasti bukan favorit. [R8] |
| D8 | Retensi Trash biasanya 30 hari, bukan jaminan mutlak; pengguna/sistem dapat menghapusnya. Memindahkan ke Trash/karantina belum tentu langsung membebaskan ruang. | Gunakan `DATE_EXPIRES` jika tersedia; tampilkan batas pemulihan aktual dan “ditandai untuk dibersihkan”, bukan ruang sudah bebas. Jangan menjanjikan Undo setelah purge/uninstall/izin dicabut. [R8] |

Tidak memperkecil cakupan secara diam-diam: bila rekomendasi ditolak, revisi desain, izin, acceptance criteria, dan estimasi sebelum langkah bergantung dimulai. Ketentuan “semua WhatsApp”, Android 8+, dan satu dialog universal tidak boleh dicentang selesai dengan fallback yang lebih sempit tanpa persetujuan.

## 4. Arsitektur yang diusulkan setelah D1–D8 disepakati

- Gunakan **satu shell**: `tidyr/src-tauri`, Android generated project di `src-tauri/gen/android`. Jangan membuat shell Tauri kedua.
- Kotlin handwritten ditempatkan dalam plugin lokal `tidyr/plugins/tauri-plugin-storage-android/android/`, bukan menumpuk implementasi di `MainActivity` generated. Isinya `MediaBridge`, `SafBridge`, dan konstanta/pencocokan path WhatsApp. Rust plugin menghubungkan lifecycle, permission, dan callback native. [R5]
- `tidyr-core`: keputusan keeper, dedupe, aturan, validasi rencana, model jurnal, dan status hasil; tidak bergantung Android SDK/Tauri.
- `ui/src/lib/platform/`: kontrak bersama dan adapter desktop/Android. `api.ts` yang ada menjadi facade, bukan engine bisnis baru. Reuse komponen dan i18n, dengan layout mobile.
- Batasi updater, pembuka folder OS, dan capability desktop ke desktop. Android memakai pembaruan Play Store; tidak memuat updater desktop.
- Tidak menambah Room/Hilt/Compose atau library animasi. SQLite tetap berada di lapisan Rust; Kotlin hanya API platform.

### Kontrak lintas lapisan

1. Identitas sumber bertipe: filesystem desktop, item MediaStore (URI + volume + ID), atau dokumen SAF (authority + document/tree ID + grant). Nama tampilan dan `relativePath` hanyalah metadata, bukan otoritas akses.
2. Snapshot scan: ID pekerjaan, cakupan izin/sumber, ukuran, mtime satuan detik, MIME, dimensi bila tersedia, favorit diketahui/tidak, dan generation/version bila didukung. Metadata dikirim bertahap dengan antrean terbatas.
3. Pembacaan: Kotlin membuka content URI; Rust meng-hash stream melalui file descriptor/JNI dengan kepemilikan FD eksplisit. Tidak mengirim isi video/base64 lewat JS/JSON. Provider non-seekable memakai hashing sequential yang benar, bukan hash parsial palsu.
4. Plan tersimpan native memiliki ID/revisi. Apply hanya menerima pilihan atas plan yang direview, bukan URI bebas dari frontend. Revisi pilihan/keeper membatalkan persetujuan lama.
5. Sebelum apply, periksa kembali akses, identitas, perubahan konten, dan keberadaan keeper. Item berubah mengharuskan rescan/review; metadata saja tidak membuktikan byte-identical. Validasi keeper mencakup gabungan aksi semua kategori agar aturan screenshot/WhatsApp tidak ikut menghapus keeper.
6. Journal mencatat session/action/request ID, snapshot/hash, tujuan aktual, status sebelum/sesudah, dan data inverse. Status konseptual: prepared → awaiting consent → reconciling → applied / denied / skipped / failed / unknown; Undo memiliki hasil per item juga.
7. Callback `RESULT_OK` bukan pengganti verifikasi hasil tiap item. Crash sebelum callback diselesaikan lewat query state saat startup; hilang akses bukan bukti item telah dihapus.
8. Semua operation worker terikat lifecycle. Cancel membatalkan query/hash dan mencegah request berikutnya; tidak mengklaim dapat membatalkan operasi sistem yang sudah disetujui. Tanpa service scan latar belakang atau wake lock baru.

## 5. Urutan pekerjaan, ukuran satu perubahan terfokus

Semua nama file baru di bawah ini adalah target rencana, belum dibuat. Setiap langkah memperbarui keputusan dan bukti di `tidyr/docs/ANDROID.md` setelah dokumen arsitektur itu dibuat pada P0. Commit lokal kecil; tidak push atau publish tanpa instruksi terpisah.

### P0 — Sahkan kontrak platform dan acceptance criteria

- **Prasyarat:** tidak ada. **Penanggung jawab:** pemilik produk + engineer arsitektur.
- Putuskan D1–D8; catat persetujuan beserta perubahan brief tanpa menghapus riwayat keputusan.
- Buat `tidyr/docs/ANDROID.md` sebagai kontrak implementasi dan matriks OS/izin. Tentukan device Snapdragon 6xx spesifik, dataset, total byte, dan apakah target 30 detik mencakup hashing penuh.
- Verifikasi kebijakan broad photo/video access sejak awal; siapkan argumentasi penggunaan inti, bukan menganggap tanpa all-files berarti otomatis diterima Play.
- **Lulus:** tidak ada kontradiksi yang memengaruhi keselamatan/akses yang belum diputuskan. Tidak mulai mutasi file sebelum gerbang ini.
- **Rollback:** rencana/dokumen saja; tidak menyentuh data pengguna.

### P1 — Scaffold Android dan isolasi desktop

- **Prasyarat:** P0. **Area:** konfigurasi `src-tauri`, generated Android project, skeleton plugin lokal.
- Pin versi kompatibel JDK, Android SDK/NDK, Gradle, Tauri, dan Rust di petunjuk build. Instal hanya prasyarat yang dibutuhkan; izin sistem/signing tetap persetujuan terpisah.
- Jalankan `tauri android init`; mulai dari arm64 device dan x86_64 emulator, lalu build seluruh empat ABI brief sebelum gerbang rilis.
- Pisahkan dependency/registrasi updater dan capability per platform. Tinjau ignore `src-tauri/gen/` agar sumber/config Android yang diperlukan dapat direproduksi tanpa menyimpan build output atau secrets.
- **Verifikasi:** `npx @tauri-apps/cli android dev` dari `tidyr/ui`; UI Svelte nyata tampil dan event native sampai ke frontend. `cargo check -p tidyr` pada lingkungan desktop berprasyarat lengkap.
- **Lulus:** aplikasi Android dapat dibangun ulang dari checkout dan desktop tetap compile; tidak ada updater Android.
- **Rollback:** lepaskan target/plugin Android; tidak mengubah database desktop.

### P2 — Kontrak resource, plan, dan jurnal bersama

- **Prasyarat:** P0, P1. **Area:** model/refactor terbatas `tidyr-core`, DTO bridge, kontrak TS platform.
- Desain dan implementasi identitas bertipe, pembacaan stream, kategori/aksi Android, serta serialisasi jurnal versioned. Jalankan LSP references sebelum mengganti simbol publik; migrasikan semua pemanggil langsung.
- Pertahankan jalur filesystem desktop dan pembacaan jurnal lama; migrasi data memakai transaksi dan diuji dengan database lama, bukan memalsukan content URI sebagai `PathBuf`.
- Tentukan satu pemilik SQLite dan penulisan jurnal; tidak ada dua executor yang mengubah sesi sama.
- **Verifikasi:** tes core terfokus untuk serialisasi/migrasi dan invariant; `cargo check -p tidyr-cli -p tidyr`; `npm run check` di `tidyr/ui`.
- **Lulus:** satu representasi keputusan yang dapat dipakai backend desktop dan Android; format jurnal lama tetap terbaca.
- **Rollback:** backup sebelum migrasi; jangan downgrade database baru secara paksa atau menghapus jurnal.

### P3 — Permission, discovery, dan scan MediaStore/SAF read-only

- **Prasyarat:** P1, P2. **Area:** plugin Kotlin, command Rust Android.
- Tangani full/partial/denied access per jenis media, reselection, pencabutan izin saat resume, grant SAF persistable, volume SD lepas, serta cursor/null/error.
- Query gambar/video terindeks memakai parameter selection; keluarkan pending/trashed dari kandidat. Identitas lintas volume tidak boleh bertabrakan.
- WhatsApp dikenali dari segmen `RELATIVE_PATH`, bukan substring nama sembarang. Uji legacy path dan modern `Android/media/com.whatsapp/WhatsApp/Media`; `.Statuses`, Sent, serta sticker yang tak terindeks ditangani melalui cakupan SAF yang disepakati.
- Metadata berjalan per batch di worker; cancel menutup cursor/FD dan membuang hasil plan parsial. Tidak ada klaim “semua media” pada partial access.
- **Verifikasi:** instrumentation test permission/revocation/provider di emulator; smoke pada perangkat nyata berisi WhatsApp, termasuk media tidak terindeks dan file Unicode. Tidak ada mutasi media.
- **Lulus:** sumber, jumlah, batas akses, progress, dan cancel benar untuk seluruh matriks yang disetujui.
- **Rollback:** hapus metadata/cache pekerjaan, bukan media.

### P4 — Dedupe BLAKE3 streaming dan keeper

- **Prasyarat:** P2, P3. **Area:** pipeline dedupe core dan bridge FD.
- Reuse ukuran → partial hash bila seekable → full BLAKE3; checksum keputusan tetap full hash. Batasi concurrency/buffer dan periksa cancel di antara pembacaan, termasuk satu video besar.
- Dedup identitas item yang terlihat lewat MediaStore dan SAF agar file sama tidak menjadi dua aksi. Jika alias tidak dapat dipastikan, jangan jalankan dua mutasi berpotensi tumpang tindih tanpa resolusi sumber.
- Cache menggunakan identitas sumber + versi/snapshot; jangan mengandalkan path/mtime saja. Invalidasi bila database MediaStore berubah atau grant berubah.
- Exact duplicate berarti byte stream identik, bukan foto mirip. Dimensi/ukuran biasanya sama di grup exact; alasan keeper tidak boleh mengaku memilih kualitas lebih tinggi tanpa bukti. Uji efek redaksi metadata Android sebelum mengklaim kesamaan byte file asli; jangan menambah `ACCESS_MEDIA_LOCATION` diam-diam.
- **Verifikasi:** test core dengan stream berbeda/sama/non-seekable/error, cancel, FD ownership; instrumentation hash content URI nyata dengan hash referensi pada data uji yang diketahui.
- **Lulus:** tidak pernah menyarankan non-identical sebagai duplikat; RAM tidak tumbuh mengikuti ukuran video; minimal satu keeper global.
- **Rollback:** buang cache/plan yang belum diterapkan; media tidak berubah.

### P5 — Aturan Android dan rencana murni

- **Prasyarat:** P2–P4. **Area:** aturan/plan Rust, pengaturan tersimpan.
- Implementasikan screenshot umur default 30 hari (ON), WhatsApp Sent (OFF), video lama/non-favorit di Saran (OFF), video besar >100 MB dan umur 90 hari (OFF); parameter dapat diubah pengguna.
- Cocokkan segmen folder screenshot klasik dan `Pictures/Screenshots`, unit waktu detik, batas umur, MIME, metadata hilang, serta nama Unicode. Jam acuan dibekukan untuk satu plan.
- Semua aturan mengeluarkan alasan Indonesia. Gabungkan kandidat lintas kategori menjadi satu aksi per resource; aturan tambahan tidak boleh menargetkan seluruh anggota grup duplikat.
- **Verifikasi:** tes deterministik aturan, default, batas waktu/ukuran, favorit unknown, overlap kategori, perubahan keeper, dan pure planning tanpa penulisan media.
- **Lulus:** semua kategori v1 ada; Saran tidak ikut apply default; perubahan saklar/parameter menghasilkan plan yang dapat direview ulang.
- **Rollback:** reset pengaturan/plan baru; jangan mengubah file.

### P6 — UI mobile dan adapter platform

- **Prasyarat:** P2, P5. **Area:** `ui/src/lib/platform`, komponen Svelte, i18n Indonesia.
- Reuse beranda/scan/review/applying/done/history/settings; sesuaikan safe area, back navigation, orientasi, dan layar kecil.
- Tambah tab Duplikat/Screenshot/WhatsApp/Saran; thumbnail hanya sumber berizin, daftar virtual, ubah keeper, pilihan per item/kategori, alasan, dan preview dampak. Folder manual tetap ada.
- Bedakan akses terbatas, ditolak, tidak ada temuan, gagal scan, menunggu dialog, hasil parsial, dan expired. Tampilkan jumlah request/dialog dan keterbatasan retensi yang disetujui.
- **Verifikasi:** `npm run check`; `npm run build`; uji surface nyata WebView emulator/perangkat, TalkBack, fokus, ukuran teks besar, tombol Back, dan restore setelah rotasi. Web mock bukan bukti native.
- **Lulus:** seluruh alur review dapat dilakukan tanpa menerapkan aksi; desktop tidak kehilangan fungsi.
- **Rollback:** batalkan perubahan UI mobile; backend hanya read-only sebelum P7/P8 lulus.

### P7 — Jurnal Android dan rekonsiliasi crash

- **Prasyarat:** P2, P3, P5. **Area:** journal core + coordinator Android; belum mengaktifkan mutasi dari UI.
- Commit write-ahead record sebelum menyerahkan request ke Android, termasuk snapshot, hash, plan revision, batch membership, dan inverse.
- Simpan status pending lintas recreation/process death. Rekonsiliasi prepared/awaiting/reconciling terhadap provider ketika app dibuka kembali; tidak me-replay request yang hasilnya belum diketahui.
- Rancang recovery untuk aksi media dan setiap sublangkah SAF. Operasi dengan hasil unknown tidak ditandai sukses/Undone. Tombol rollback menjalankan recovery nyata, termasuk consent restore jika diperlukan.
- **Verifikasi:** tes state machine dan migrasi, serta instrumentation process death pada batas sebelum request, setelah persetujuan sebelum callback, dan sebelum commit hasil. Uji kegagalan penulisan jurnal karena storage penuh.
- **Lulus:** tidak ada mutasi bila write-ahead gagal; tidak ada duplikasi operasi atau sukses palsu setelah restart.
- **Rollback:** hentikan apply baru tetapi pertahankan jurnal dan akses pemulihan.

### P8 — Apply media, Trash, dan Undo end-to-end

- **Prasyarat:** P3–P7 dan persetujuan D1/D4/D8. **Area:** MediaBridge + coordinator, integrasi UI.
- Revalidasi plan, akses, konten dan keeper; simpan jurnal lalu buka `createTrashRequest(..., true)`. URI harus item MediaStore milik snapshot; URI SAF tidak boleh dikirim ke API ini.
- Ukuran request ditentukan batas API dan bukti device; uji 100, 1.000, 2.000, dan 5.000 item sebagai pengujian terarah. Jangan otomatis mengulang ketika hasil belum pasti.
- Handle cancel/deny, file hilang, expired, dan hasil parsial. Query `IS_TRASHED`/expiry setelah callback; jangan samakan semua error akses dengan file hilang.
- Undo memakai `createTrashRequest(..., false)`, dengan dialog sistem bila diperlukan; simpan hasil per item dan jelaskan item tak terpulihkan.
- **Verifikasi:** instrumentation + observasi dialog/perubahan galeri nyata; allow/deny/Back/kill/restart/permission revoked serta satu anggota grup berubah/hilang sebelum apply.
- **Lulus:** scan → review → Trash → restart → Undo mengembalikan media yang masih tersedia; tidak ada panggilan hapus permanen.
- **Rollback:** nonaktifkan apply baru bila ada cacat; pulihkan hanya item sesi ini yang terverifikasi, jangan mengosongkan Trash atau menghapus jurnal.

### P9 — SAF organize, quarantine 30 hari, dan Undo

- **Prasyarat:** P3–P7; D5 disetujui. **Area:** SafBridge + executor/journal Rust, UI source selection.
- Pakai `DocumentsContract`/DocumentsProvider dan grant aktual, bukan `File.delete()` pada URI. Periksa kemampuan create/move/rename/delete dan ancestry tree, tanpa menimpa file bernama sama.
- Utamakan move provider yang dapat dilacak; bila harus copy, stream ke dokumen baru, verifikasi hash/panjang, catat tujuan aktual, baru lepaskan sumber. Jangan melepaskan satu-satunya salinan sebelum inverse yang terverifikasi tersedia.
- Karantina SAF disimpan pada tree lokal berizin, bukan satu-satunya salinan di app-private storage yang terhapus saat uninstall. Metadata recovery harus dapat ditemukan kembali setelah grant diberikan ulang. Jelaskan konsekuensi uninstall/izin dicabut.
- Karantina SAF tidak diklaim menghemat ruang sebelum purge; retensi 30 hari dan pengecualian purge mengikuti invariant. Tidak purge otomatis saat scan. Folder kosong hanya dihapus dengan kemampuan provider dan pemeriksaan kosong yang aman; jangan memakai operasi recursive delete yang dapat menghapus isi baru.
- Batasi provider ke penyimpanan lokal yang diverifikasi; jangan diam-diam mengunduh file cloud karena pengguna memilih provider SAF. Provider/operasi yang tidak dapat memenuhi invariant harus dilaporkan tidak didukung, bukan dipaksa dengan delete permanen.
- **Verifikasi:** instrumentation pada provider lokal/SD: benturan nama, rename aktual berbeda, storage penuh, izin dicabut, read-only, copy terputus, hash mismatch, crash setiap batas jurnal, purge sebelum/setelah retensi, dan restore setelah nama asli dipakai file lain.
- **Lulus:** seluruh fitur SAF v1 yang disepakati berjalan dengan inverse terverifikasi; file asli atau salinan terverifikasi selalu tersedia sepanjang retensi.
- **Rollback:** hentikan mutasi lanjutan, pertahankan kedua salinan bila hasil unknown, rekonsiliasi lalu restore dari journal; jangan menghapus karantina saat membatalkan perubahan kode.

### P10 — Gate integrasi dan paket Play-ready

- **Prasyarat:** P8, P9. **Area:** build Android, acceptance, dokumentasi, aset listing.
- Uji versi minimum yang disetujui, API 33/34/35/36, full/partial/denied, arm64 perangkat fisik dan x86_64 emulator; API 30–32 hanya bila opsi legacy disetujui. Keempat ABI brief harus terbangun atau perubahan dukungannya mendapat persetujuan.
- Benchmark terarah pada perangkat/dataset yang ditetapkan P0: laporkan cold/warm cache, metadata time, full plan time, total byte dibaca, peak RAM, dan respons cancel. Target <30 detik tidak dapat dijanjikan dari hitungan 10.000 item tanpa batas total byte; jangan mengganti pengukuran full plan dengan metadata-only tanpa persetujuan.
- Periksa manifest **hasil merge release** dan capability final; tanpa izin terlarang, service/wake lock tak disetujui, analytics, atau updater desktop. Tinjau backup OS agar jurnal/URI/hash tidak ikut cloud backup yang bertentangan dengan janji lokal.
- Buat APK untuk QA dan AAB release; periksa semua native library, termasuk SQLite/BLAKE3/Tauri, untuk ABI dan kompatibilitas page size 16 KB serta instalasi APK yang dihasilkan dari AAB. [R9]
- Gunakan target SDK minimal API 36 berdasarkan persyaratan Play yang dibaca; periksa ulang pada waktu submit. Keystore/upload key tidak masuk Git; pemilik akun menangani signing secret dan Play App Signing. [R6]
- Siapkan privacy policy, Data Safety, deklarasi izin foto/video broad access, content rating, listing/screenshot Indonesia, dan instruksi reviewer. Klaim “tidak mengumpulkan data” harus cocok dengan binary, backup, SDK, dan perilaku jaringan aktual. [R7]
- Tahapan eksternal: internal test → closed test bila diwajibkan akun → permohonan production access → review → publikasi setelah persetujuan pemilik. Akun personal baru yang memenuhi kriteria kebijakan membutuhkan minimal 12 tester opted-in terus-menerus 14 hari; internal testing tidak menggantikannya. [R10]
- Siapkan perubahan `TidyrWeb` sebagai tugas repo terpisah: tautan Android hanya ketika rilis tersedia; pHash tetap tidak diiklankan. Tidak melakukan push/deploy otomatis.
- **Lulus teknis:** semua acceptance keselamatan punya bukti Android, APK/AAB nyata dapat dipasang, build reproducible, desktop tetap lulus gate. **Selesai produk:** persetujuan Play dan website rilis terverifikasi, bukan diasumsikan.
- **Rollback:** hentikan rollout melalui akun berwenang; pertahankan jalur recovery dan kompatibilitas jurnal pada build perbaikan. Jangan downgrade data secara merusak.

## 6. Dependensi dan pekerjaan paralel

```mermaid
flowchart TD
  P0[P0 Keputusan] --> P1[P1 Scaffold]
  P1 --> P2[P2 Kontrak bersama]
  P2 --> P3[P3 Scan dan izin]
  P3 --> P4[P4 Hash dan keeper]
  P4 --> P5[P5 Aturan dan plan]
  P5 --> P6[P6 UI mobile]
  P5 --> P7[P7 Journal recovery]
  P6 --> P8[P8 Trash dan Undo media]
  P7 --> P8
  P6 --> P9[P9 SAF reversible]
  P7 --> P9
  P8 --> P10[P10 Gate dan Play-ready]
  P9 --> P10
```

P6 dan P7 dapat berjalan paralel setelah DTO dibekukan: UI dan journal/coordinator memiliki pemilik file berbeda. Setelah kontrak coordinator stabil, implementasi native P8 dan P9 dapat paralel pada MediaBridge/SafBridge; satu integration owner menangani coordinator, i18n, dan hook UI bersama. Tidak membuka beberapa agent untuk mengedit `plan.rs`/`journal.rs` bersamaan. Persiapan akun, policy URL, dan rekrutmen tester dapat dimulai sejak P0 tanpa menerbitkan aplikasi.

## 7. Verifikasi, bukti, dan protokol perubahan rencana

Perintah desktop yang sudah ada tetap dipertahankan. Jalankan yang mencakup perubahan terkait setelah edit terakhir; full gate berikut pada integrasi lintas platform/rilis, bukan di setiap langkah kecil:

```sh
# Dari tidyr/
cargo fmt --all -- --check
cargo clippy -p tidyr-core -p tidyr-cli --all-targets -- -D warnings
cargo test -p tidyr-core -p tidyr-cli
cargo check -p tidyr

# Dari tidyr/ui/
npm run check
npm run build
npx @tauri-apps/cli android build --help
```

Setelah P1, catat perintah Gradle yang benar dari generated project untuk unit test bridge, instrumentation dengan perangkat tersambung, dan build AAB. Jangan menganggap nama task/variant sebelum scaffold tersedia. Android build/help saja bukan bukti scan, dialog Trash, atau Undo berhasil. Hindari harness tiruan sebagai pengganti build `src-tauri` Android nyata.

Bukti penerimaan wajib mencakup: keeper lintas kategori, dry-run read-only, tidak overwrite, write-ahead sebelum mutasi, crash dan partial recovery, Unicode, file berubah/hilang, storage penuh, pencabutan izin, screen reader, serta manifest release tanpa izin terlarang. Tes memakai dataset milik pengujian, bukan menghapus media pribadi pengguna.

Review risiko sebelum menyelesaikan plan ini: hapus permanen vs Trash, API/izin legacy, core path-only, dialog batch/atomicity, Downloads tree, akses WhatsApp, last-opened palsu, retensi/space claim, dan kalender Play semuanya dipetakan ke keputusan atau exit gate. Belum ada klaim bahwa rencana sudah lulus emulator/perangkat atau benchmark.

Setiap perubahan P0/kontrak harus mencatat alasan, bukti, dampak langkah dependen, dan persetujuan pengguna jika mengubah cakupan/izin/invariant. Langkah boleh dipecah, bukan dilewati diam-diam; keputusan belum selesai menahan langkah yang bergantung. Temuan tes yang melanggar invariant menghentikan apply baru sampai akar masalah diperbaiki.

## 8. Estimasi dan ketergantungan manusia

[INFERENCE] Anggaran awal implementasi dan hardening: **4–6 minggu kerja** untuk satu engineer, sesudah P0 dan akses SDK/perangkat siap; estimasi ulang setelah spike P1/P3. Ini bukan janji tanggal rilis.

Estimasi brief 10–12 hari belum memasukkan refactor URI/core, seluruh jalur SAF, crash rekonsiliasi, variasi provider/OEM, dan kemungkinan closed test wajib. Lama review/approval Google di luar kendali agent. Pemilik produk perlu menuntaskan keputusan D1–D8, menyediakan perangkat/data uji dan akun Play, mengelola signing key, memenuhi testing akun, serta menyetujui upload/publikasi dan perubahan repo website.

## Referensi resmi

- **R1 — MediaStore requests:** https://developer.android.com/reference/android/provider/MediaStore#createTrashRequest(android.content.ContentResolver,%20java.util.Collection%3Candroid.net.Uri%3E,%20boolean) — Trash/restore; bandingkan `createDeleteRequest` pada halaman yang sama untuk penghapusan permanen, API 30 dan limit request target API 36+.
- **R2 — Shared media/permission:** https://developer.android.com/training/data-storage/shared/media — akses media aplikasi lain, ContentResolver, MediaStore dan izin.
- **R3 — Partial access dan izin legacy:** https://developer.android.com/about/versions/14/changes/partial-photo-video-access — `READ_EXTERNAL_STORAGE` maxSdk 32, full/partial/denied dan lifecycle grant.
- **R4 — SAF restrictions:** https://developer.android.com/about/versions/11/privacy/storage#document-access-restrictions — root Downloads tidak dapat dipilih sebagai tree.
- **R5 — Tauri mobile plugin:** https://v2.tauri.app/develop/plugins/develop-mobile/ — Kotlin plugin dan panggilan Rust/native.
- **R6 — Target SDK Play:** https://developer.android.com/google/play/requirements/target-sdk — persyaratan aplikasi baru target API 36 mulai 31 Agustus 2026; cek ulang saat submit.
- **R7 — Review izin foto/video:** https://support.google.com/googleplay/android-developer/answer/15800983?hl=en — broad photo/video permission memerlukan deklarasi dan review.
- **R8 — MediaStore columns:** https://developer.android.com/reference/android/provider/MediaStore.MediaColumns — `DATE_MODIFIED`, `IS_FAVORITE`, `IS_TRASHED`, dan `DATE_EXPIRES` (retensi Trash biasanya 30 hari).
- **R9 — Native page sizes:** https://developer.android.com/guide/practices/page-sizes — validasi library native dan packaging untuk 16 KB.
- **R10 — Testing akun personal:** https://support.google.com/googleplay/android-developer/answer/14151465?hl=en — closed test minimal 12 tester selama 14 hari untuk akun yang termasuk kebijakan.
