## Chore / dokumentasi / tooling

{{summary}}

**Alasan**

## File berubah

{{files}}

Statistik diff: {{stats}}

## Risiko

- [ ] Tidak mengubah perilaku runtime produksi
- [ ] Mengubah build/deploy/variabel lingkungan (jelaskan di bawah)

## Checklist

- [ ] `cargo test --workspace` di folder `rust` lulus (atau dibatasi ke modul yang diubah, sebutkan cakupannya)
- [ ] `cargo fmt --all -- --check` lulus
- [ ] Tidak ada secret baru di repo atau image
