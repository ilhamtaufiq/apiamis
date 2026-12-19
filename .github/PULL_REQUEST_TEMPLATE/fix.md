## Fix

{{summary}}

**Gejala / repro**

1.
2.

**Penyebab**

**Perbaikan**

{{commits}}

## File berubah

{{files}}

Statistik diff: {{stats}}

## Checklist

- [ ] Repro terkonfirmasi sebelum perbaikan dan tidak muncul lagi sesudahnya
- [ ] `cargo test --workspace` di folder `rust` lulus (atau dibatasi ke modul yang diubah, sebutkan cakupannya)
- [ ] `cargo fmt --all -- --check` lulus
- [ ] Tidak ada regresi di modul tetangga
- [ ] Tidak ada secret atau data pribadi di diff

## Test plan

1.
2.
