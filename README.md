# ineedspace

Desktop app buat jalanin beberapa agent sekaligus. Saya pakai buat bug
bounty, makanya skill bawaannya soal itu.

Tiap agent punya chat, setting, avatar, `AGENTS.md`, dan `MEMORY.md`
sendiri. Modelnya bisa dari opencode (gratis), omp, freepi, atau CLI
ACP lain yang sudah kamu login sendiri. Kalau CLI-nya belum ada, ada
tombol Install. Tidak install sendiri tanpa kamu klik.

Di kanan ada todo sama browser. Todo diisi agent pas kerja. Browser
bisa kamu ambil alih pas kena captcha atau 2FA, klik Done, agent
lanjut lagi di tab yang sama.

## Jalanin

```bash
cargo run --release
cargo run --release -- doctor
```

Buat model gratis opencode:

```bash
npm install -g opencode-ai
```

Data disimpan di `~/.ineedspace`. Ganti pakai `INEEDSPACE_DATA`
kalau mau.

## Windows

```bash
installer/build-windows.sh
```

Hasilnya exe, installer, sama zip portable di `dist/`.

## Lainnya

Ada mailbox antar agent, channel, routine, plugin MCP, sama API lokal
di `ineedspace serve`. Detailnya lihat `ineedspace --help`.
