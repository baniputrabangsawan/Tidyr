// Indonesian UI strings. All user-facing text lives here so English can be
// added later by mirroring this module (design the i18n layer for that).

export const id = {
  appName: "Tidyr",
  tagline: "Rapikan folder tanpa takut kehilangan file",

  previewNoticeTitle: "Mode Pratinjau Web.",
  previewNoticeBody:
    "Berjalan di browser biasa, jadi semua aksi dan data disimulasikan untuk mencoba antarmukanya. Versi desktop memproses berkas Anda sungguhan dan 100% lokal.",

  nav: {
    home: "Beranda",
    plan: "Rencana",
    applying: "Menerapkan",
    done: "Selesai",
    history: "Riwayat",
    settings: "Pengaturan",
  },

  onboarding: [
    {
      title: "Rencana dulu, aksi belakangan",
      body: "Pilih folder, klik Analisis, dan periksa rencananya. Tidak ada yang berubah sebelum Anda setuju.",
    },
    {
      title: "Tidak ada yang terhapus permanen",
      body: "File yang disingkirkan masuk karantina 30 hari dan bisa dikembalikan kapan saja.",
    },
    {
      title: "Semua bisa diurungkan",
      body: "Setiap sesi punya tombol Urungkan satu klik di layar Riwayat.",
    },
  ],
  onboardingNext: "Lanjut",
  onboardingStart: "Mulai",

  stepper: {
    label: "Langkah",
    steps: {
      pick: "Pilih Folder",
      scan: "Analisis Mendalam",
      plan: "Tinjau Rencana",
      apply: "Terapkan & Urungkan",
    },
  },

  home: {
    chooseFolder: "Pilih folder lain",
    dropHint: "Seret folder ke sini, atau klik untuk memilih",
    analyze: "Analisis",
    mode: "Mode merapikan",
    modeByType: "Berdasarkan jenis",
    modeByDate: "Berdasarkan tanggal (EXIF)",
    empty: "Belum ada folder. Pilih folder untuk mulai.",
    protectedError:
      "Folder ini dilindungi sistem dan tidak bisa dirapikan. Pilih folder seperti Unduhan atau Dokumen.",
    detectedTitle: "Folder terdeteksi",
    detectedHint: "Klik salah satu folder, lalu tekan Analisis. Tidak ada berkas yang diubah.",
    detectedLoading: "Mendeteksi folder…",
    detectedNone:
      "Tidak ada folder umum yang terdeteksi. Pilih folder lain di bawah untuk mulai.",
    selectedTitle: "Folder terpilih",
    selectedHint: "Hasil analisis hanya berupa rencana. Tidak ada yang dipindah sampai Anda menekan Terapkan.",
    files: "berkas",
    customTitle: "Folder lain",
    lastUsedBadge: "Terakhir dipakai",
    scanningNow: "Menyiapkan…",
  },

  scan: {
    title: "Memindai…",
    files: "file dipindai",
    hashed: "file diperiksa",
    remaining: "sisa",
    seconds: "detik",
    minutes: "menit",
    starting: "Menyiapkan pemindaian…",
    phase_scan: "Memindai file",
    phase_hash: "Mencari file kembar",
    cancel: "Batal",
    unreadable: "tidak bisa dibaca",
    symlinks: "tautan dilewati",
    emptyFiles: "file kosong",
  },

  plan: {
    title: "Rencana",
    summaryFiles: "file ditemukan",
    tabs: {
      duplikat: "Duplikat",
      rapikan: "Rapikan",
      installer: "Installer lama",
      folder_kosong: "Folder kosong",
    },
    selectAll: "Pilih semua",
    deselectAll: "Batal pilih semua",
    keeper: "Dipertahankan",
    setKeeper: "Jadikan yang dipertahankan",
    before: "Sekarang",
    after: "Sesudah",
    apply: "Terapkan rencana",
    confirmTitle: "Yakin terapkan?",
    confirmBody:
      "Rencana ini besar. Periksa lagi — semua aksi bisa diurungkan, tapi lebih aman memastikan dulu.",
    confirmYes: "Ya, terapkan",
    confirmNo: "Kembali",
    empty: "Tidak ada aksi pada tab ini. Semua sudah rapi!",
    all: "Semua",
    activeActions: "aksi aktif",
    from: "dari",
    to: "ke",
    showing: "Menampilkan",
    of: "dari",
    actionsTotal: "aksi",
    groupsTotal: "grup duplikat",
    toggleGroup: "Pilih / batal grup ini",
    saves: "hemat",
    moreFiles: "berkas lainnya",
    previewTitle: "Pratinjau sebelum & sesudah",
    previewBefore: "Sekarang",
    previewAfter: "Sesudah",
    previewHint:
      "Jumlah berkas per folder jika rencana ini diterapkan. Angka berubah saat Anda menyalakan atau mematikan aksi.",
    previewChanged: "berubah",
    previewEmptied: "jadi kosong",
    previewUnchanged: "tetap",
    previewMore: "folder lainnya",
  },

  applying: {
    title: "Menerapkan rencana…",
    cancel: "Batal",
    cancelling: "Membatalkan…",
    cancelled: "Dibatalkan. Semua yang sudah berjalan tetap bisa diurungkan.",
    actionsDone: "aksi selesai",
    skipped: "dilewati",
    starting: "Menyiapkan…",
  },

  done: {
    title: "Selesai!",
    moved: "file dipindah",
    quarantined: "file dikarantina",
    undo: "Urungkan sesi ini",
    backHome: "Kembali ke Beranda",
    skipped: "Dilewati",
    failed: "Gagal",
    notAppliedTitle: "aksi tidak dijalankan",
    notAppliedBody:
      "Berkas berikut dilewati dengan sengaja agar tidak ada kehilangan data (misalnya berubah sejak dipindai, sedang terbuka di aplikasi lain, atau namanya bentrok). Tidak ada yang dihapus.",
    andMore: "aksi lainnya",
    summaryTitle: "Ringkasan sesi",
    summaryHint:
      "Semua aksi tercatat di jurnal lokal. Anda bisa mengurungkan seluruh sesi ini kapan saja dari sini atau dari tab Riwayat.",
    undoPartialTitle: "berkas tidak bisa dikembalikan",
    undoPartialBody:
      "Berkas lain sudah dikembalikan ke lokasi semula. Berkas di bawah ini tidak bisa dipulihkan karena sudah tidak ada di karantina maupun di lokasi tujuan — kemungkinan dihapus atau dipindah manual. Sesi tetap tercatat di Riwayat.",
  },

  history: {
    title: "Riwayat",
    undo: "Urungkan",
    undone: "Sudah diurungkan",
    undonePartial: "Sebagian diurungkan",
    undoPartialCount: "berkas tidak bisa dikembalikan (lihat detail di bawah)",
    empty: "Belum ada sesi. Terapkan sebuah rencana dulu.",
    quarantinedFiles: "File karantina",
    restore: "Pulihkan",
    restoredTo: "Dipulihkan ke",
    crashTitle: "Ada sesi yang terputus",
    crashBody:
      "Aplikasi sepertinya berhenti saat menerapkan rencana. Pulihkan atau selesaikan?",
    crashRollback: "Kembalikan seperti semula",
    recoveryRollbackAll: "Kembalikan semua",
    recoveryLater: "Nanti",
    recoverySuccess: "Seluruh berkas sesi yang terhenti berhasil dikembalikan ke kondisi awal.",
    purgedNotice: "file karantina kedaluwarsa dihapus permanen",
    moved: "dipindah",
    quarantined: "dikarantina",
    failed: "Gagal",
    showingRows: "Menampilkan",
    ofRows: "dari",
  },

  settings: {
    title: "Pengaturan",
    quarantineDir: "Lokasi karantina",
    quarantineSize: "Ukuran karantina",
    openFolder: "Buka folder",
    retention: "Karantina disimpan (hari)",
    excluded: "Folder yang dikecualikan",
    addExcluded: "Tambah",
    removeExcluded: "Hapus",
    excludedPlaceholder: "Path folder yang dikecualikan...",
    excludedEmpty: "Belum ada folder yang dikecualikan.",
    updaterPlaceholderNotice: "Pembaruan otomatis dinonaktifkan (kunci publik belum dikonfigurasi).",
    autoUpdate: "Periksa pembaruan otomatis",
    language: "Bahasa",
    theme: "Tema",
    themeSystem: "Sistem",
    themeLight: "Terang",
    themeDark: "Gelap",
    openDataDir: "Buka folder data aplikasi",
    checkUpdate: "Periksa pembaruan",
    updateAvailable: "Versi baru tersedia",
    updateNow: "Perbarui sekarang",
    updateLater: "Nanti",
    updateSkip: "Lewati versi ini",
    save: "Simpan",
    saved: "Pengaturan disimpan",
    privacyNote:
      "Tidyr 100% lokal. Satu-satunya koneksi jaringan adalah pemeriksaan pembaruan.",
  },

  common: {
    loading: "Memuat…",
    error: "Terjadi kesalahan",
    copyDetails: "Salin detail",
    copied: "Detail disalin",
    retry: "Coba lagi",
    close: "Tutup",
    bytes: (n: string) => n,
  },
} as const;

export type Strings = typeof id;
