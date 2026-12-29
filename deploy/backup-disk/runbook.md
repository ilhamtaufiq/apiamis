# arumanis backup disk (backup2 utama, backup1 salinan)

Skrip penulis backup terjadwal skema hybrid untuk arumanis-host. Script berjalan sebagai root,
kredensial DB dibaca dari environment container (tidak disimpan ke file/argumen/log), dan hanya
menulis ke folder terkelola:

- backup2 (`/mnt/backup2`): `harian/`, `mingguan/`, `bulanan/`
- backup1 (`/mnt/backup1`): `arumanis-backup/mingguan/`

Folder/isi lama di backup1 di luar `arumanis-backup/` tidak pernah disentuh.

## Jadwal (Asia/Jakarta)

| Timer | Waktu | Mode | Tujuan |
|---|---|---|---|
| `arumanis-backup-harian.timer` | setiap hari 01:30 (Minggu dilewati) | `harian` | backup2/harian |
| `arumanis-backup-full-mingguan.timer` | Minggu 02:30 | `full-mingguan` | backup2/mingguan atau backup2/bulanan |
| `arumanis-backup-salin-mingguan.timer` | Minggu 04:00 | `salin-mingguan` | backup1/arumanis-backup/mingguan |

- `harian`: dump DB apiamis (MySQL) + dump DB arsgis (PostgreSQL custom) + media apiamis
  incremental (file baru/berubah sejak run sukses terakhir + daftar file terhapus di manifest).
  Menyimpan 30 run terakhir.
- `full-mingguan`: dump kedua DB + seluruh media + data statis arsgis (basemap, demnas,
  artesis, rbi, dokumen, foto). Full pertama tiap bulan ditulis ke `bulanan/`; selain itu ke
  `mingguan/`. Full Minggu menggantikan run harian hari itu. Menyimpan 8 full mingguan
  non-bulanan dan 12 bulanan terakhir.
- `salin-mingguan`: menyalin full mingguan terbaru yang `SHA256SUMS`-nya terverifikasi dari
  backup2 ke backup1/arumanis-backup/mingguan (salin file, bukan dump ulang), verifikasi
  checksum salinan, menyimpan 8 salinan terakhir. Kegagalan backup1 tidak menggagalkan backup2.
- Retensi hanya menghapus run lama yang cocok pola `YYYY-MM-DD_HHMM` di folder terkelola setelah
  run baru sukses, dan selalu menyisakan minimal 3 run sukses per folder.
- Run baru ditulis ke `.partial-YYYY-MM-DD_HHMM`, diverifikasi checksum/arsip, di-rename final,
  lalu `DONE` menjadi penanda selesai.

## Pemasangan di host

```bash
install -m 700 -o root -g root arumanis-backup-disk /usr/local/sbin/arumanis-backup-disk
install -m 644 systemd/arumanis-backup-*.service systemd/arumanis-backup-*.timer /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now arumanis-backup-harian.timer \
  arumanis-backup-full-mingguan.timer arumanis-backup-salin-mingguan.timer
```

Mount permanen (`/etc/fstab`, UUID bukan nama device):

```text
UUID=EFB3-7CCA /mnt/backup2 exfat rw,nofail,uid=1000,gid=1000,fmask=0022,dmask=0022,iocharset=utf8,x-systemd.device-timeout=15s 0 0
UUID=EFBA-3CCA /mnt/backup1 exfat rw,nofail,uid=1000,gid=1000,fmask=0022,dmask=0022,iocharset=utf8,x-systemd.device-timeout=15s 0 0
```

Folder terkelola wajib punya penanda `.disk-id` berisi `backup2` (di `harian/`, `mingguan/`,
`bulanan/`) atau `backup1` (di `arumanis-backup/` dan `arumanis-backup/mingguan/`). Guard
memeriksa mount point, UUID, label, filesystem, dan penanda sebelum menulis.

## Operasi manual

```bash
/usr/local/sbin/arumanis-backup-disk full-mingguan
/usr/local/sbin/arumanis-backup-disk salin-mingguan
/usr/local/sbin/arumanis-backup-disk harian
# rencana retensi tanpa menghapus:
/usr/local/sbin/arumanis-backup-disk --dry-run
/usr/local/sbin/arumanis-backup-disk --dry-run --folder /path/folder --keep 3
```

Log ke journal (`journalctl -u arumanis-backup-full-mingguan.service`). Status tanpa secret:
`/var/lib/arumanis-backup/last-status.json` dan `status-<mode>.json`.

## Restore manual dari folder run

Pilih run di `/mnt/backup2/harian|mingguan|bulanan/<run_id>` (atau salinan backup1 di
`/mnt/backup1/arumanis-backup/mingguan/<run_id>`). Verifikasi dulu:

```bash
cd <run_dir>
sha256sum -c SHA256SUMS
```

- **MySQL apiamis**: `gzip -dc apiamis-db.sql.gz | docker exec -i <container-mysql> sh -c
  'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -uroot'` (atau mysql client lain; dump memuat
  `CREATE DATABASE default`). Jangan menaruh password di argumen.
- **PostgreSQL arsgis**: `docker exec -i <container-postgis> pg_restore -U <user> -d <db>
  --no-owner --no-privileges < arsgis-db.dump` (dump format custom `-Fc`).
- **Media**: `tar --zstd -xf media-full.tar.zst -C <folder-restore>`; untuk incremental, restore
  full terakhir dulu lalu `tar --zstd -xf media-incremental.tar.zst -C <folder-restore>`, dan
  hapus path yang tercantum di `manifest.json` field `media.deleted`.
- **Data statis arsgis**: `tar --zstd -xf arsgis-static.tar.zst -C <folder-restore>`.

## Nonaktifkan timer / salin backup1

```bash
systemctl disable --now arumanis-backup-salin-mingguan.timer
# atau semua:
systemctl disable --now arumanis-backup-harian.timer \
  arumanis-backup-full-mingguan.timer arumanis-backup-salin-mingguan.timer
systemctl stop arumanis-backup-salin-mingguan.service
```

## Keamanan / risiko

- Script root-only (`700`), tidak menulis password/token/isi `.env` ke disk, nama file, argumen
  proses, manifest, atau log. Manifest hanya memuat nama variabel env (`env_var_names`).
- exFAT tidak punya permission file dan arsip belum dienkripsi; siapa pun yang memegang disk
  dapat membaca dump/media. Kedua disk berada di host yang sama (bukan offsite).
- Jangan menulis/menghapus di luar folder terkelola; guard menolak jika penanda/UUID/mount salah.
