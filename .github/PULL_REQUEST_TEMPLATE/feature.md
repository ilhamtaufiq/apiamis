## Fitur

{{summary}}

**Siapa yang terbantu dan alur barunya**

**Perilaku**

{{commits}}

<details>
<summary>File berubah ({{branch}} → {{base}}, {{stats}})</summary>

{{files}}

</details>

## Checklist

- [ ] Peran/izin dan route yang disentuh sudah dicek
- [ ] `cargo test --workspace` di folder `rust` lulus (atau dibatasi ke modul yang diubah, sebutkan cakupannya)
- [ ] `cargo fmt --all -- --check` lulus
- [ ] Klien arumanis dan arumanis-pengawasan disesuaikan bila kontrak berubah; `/api/public/v1/*` tetap aditif agar sinkronisasi arsgis tidak putus
- [ ] Dokumentasi/panduan diperbarui bila perilaku pengguna berubah
- [ ] Tidak ada secret atau data pribadi di diff dan screenshot

## Test plan

1.
2.
