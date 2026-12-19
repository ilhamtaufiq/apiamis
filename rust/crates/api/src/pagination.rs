//! Bentuk respon paginator Laravel: `data`, `links`, dan `meta`.
//!
//! Aturan daftar nomor halaman mengikuti fixture produksi untuk halaman 1 dari
//! 25 halaman (`fixtures/live/desa_index.json`). Untuk halaman lain, aturan
//! ini belum diverifikasi terhadap Laravel dan perlu dicek ulang.

use serde_json::{json, Value};
use std::collections::HashMap;

pub const DEFAULT_PER_PAGE: u64 = 15;

/// Batas atas `per_page` eksplisit. Frontend memakai 1000 untuk master desa,
/// jadi batasnya 1000, bukan 100.
pub const MAX_PER_PAGE: u64 = 1000;

/// Batas total baris untuk mode `per_page=-1` (semua baris). Konvensinya tetap
/// dipertahankan karena dipakai peta, laporan, dan picker, tetapi satu
/// permintaan tidak lagi bisa menarik tabel tanpa batas.
pub const MAX_ALL_ROWS: u64 = 10000;

/// Jepit `per_page` eksplisit ke `MAX_PER_PAGE`.
pub fn cap_per_page(per_page: u64) -> u64 {
    per_page.min(MAX_PER_PAGE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageParams {
    pub page: u64,
    pub per_page: u64,
}

/// Ukuran halaman dari query: `per_page` adalah konvensi utama, `limit`
/// diterima sebagai alias (temuan pentest 2026-12-19: `?limit=1` sebelumnya
/// diabaikan diam-diam). `per_page` yang valid menang bila keduanya ada.
/// Nilai tidak valid, 0, atau negatif jatuh ke `default`, lalu dijepit
/// `MAX_PER_PAGE`.
pub fn per_page_param(query: &HashMap<String, String>, default: u64) -> u64 {
    let parsed = |key: &str| {
        query
            .get(key)
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|p| *p >= 1)
    };
    cap_per_page(
        parsed("per_page")
            .or_else(|| parsed("limit"))
            .unwrap_or(default),
    )
}

pub fn page_params(query: &HashMap<String, String>) -> PageParams {
    let page = query
        .get("page")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(1);
    let per_page = per_page_param(query, DEFAULT_PER_PAGE);
    PageParams { page, per_page }
}

enum Slot {
    Page(u64),
    Dots,
}

/// Nomor halaman yang ditampilkan di `meta.links`.
fn window(current: u64, last: u64) -> Vec<Slot> {
    use Slot::{Dots, Page};
    if last < 14 {
        return (1..=last).map(Page).collect();
    }
    if current <= 7 {
        let mut v: Vec<Slot> = (1..=10).map(Page).collect();
        v.push(Dots);
        v.extend([Page(last - 1), Page(last)]);
        v
    } else if current + 6 >= last {
        let mut v = vec![Page(1), Page(2), Dots];
        v.extend((last - 9..=last).map(Page));
        v
    } else {
        let mut v = vec![Page(1), Page(2), Dots];
        v.extend((current - 3..=current + 3).map(Page));
        v.extend([Dots, Page(last - 1), Page(last)]);
        v
    }
}

/// Membangun respon paginator dari baris yang sudah dipotong `LIMIT/OFFSET`.
///
/// `base_url` adalah `APP_URL` + path, tanpa query string.
pub fn paginate(data: Vec<Value>, total: u64, params: PageParams, base_url: &str) -> Value {
    paginate_with_query(data, total, params, base_url, "")
}

/// Sama seperti `paginate`, tetapi setiap link membawa `extra` (query string tanpa `page`),
/// seperti `->appends($request->query())` di Laravel.
pub fn paginate_with_query(
    data: Vec<Value>,
    total: u64,
    params: PageParams,
    base_url: &str,
    extra: &str,
) -> Value {
    let PageParams { page, per_page } = params;
    let last_page = total.div_ceil(per_page).max(1);
    let url = |p: u64| {
        if extra.is_empty() {
            format!("{base_url}?page={p}")
        } else {
            format!("{base_url}?{extra}&page={p}")
        }
    };
    let (from, to) = if total == 0 {
        (Value::Null, Value::Null)
    } else {
        let from = (page - 1) * per_page + 1;
        let to = (page * per_page).min(total);
        (json!(from), json!(to))
    };

    let mut meta_links = vec![json!({
        "active": false,
        "label": "&laquo; Previous",
        "page": Value::Null,
        "url": Value::Null,
    })];
    for slot in window(page, last_page) {
        meta_links.push(match slot {
            Slot::Page(n) => json!({
                "active": n == page,
                "label": n.to_string(),
                "page": n,
                "url": url(n),
            }),
            Slot::Dots => json!({ "active": false, "label": "...", "url": Value::Null }),
        });
    }
    let next_page = (page < last_page).then_some(page + 1);
    meta_links.push(json!({
        "active": false,
        "label": "Next &raquo;",
        "page": next_page,
        "url": next_page.map(url),
    }));

    json!({
        "data": data,
        "links": {
            "first": url(1),
            "last": url(last_page),
            "prev": (page > 1).then(|| url(page - 1)),
            "next": next_page.map(url),
        },
        "meta": {
            "current_page": page,
            "from": from,
            "last_page": last_page,
            "links": meta_links,
            "path": base_url,
            "per_page": per_page,
            "to": to,
            "total": total,
        },
    })
}

/// Paginator `LengthAwarePaginator` Laravel dengan url halaman dari pemanggil (`url_for`), agar urutan
/// dan pengodean query mengikuti `Arr::query` (`->appends($request->query())`).
///
/// Berbeda dari `paginate_with_query`:
/// - `links.prev` dan `meta.links[0]` memuat url dan nomor halaman sebelumnya bila halaman > 1
///   (`previousPageUrl()`); di halaman 1 keduanya null.
/// - `from` dan `to` null bila halaman itu kosong (`firstItem()` dan `lastItem()` memakai jumlah item di halaman).
pub fn paginate_laravel(
    data: Vec<Value>,
    total: u64,
    params: PageParams,
    base_url: &str,
    url_for: &dyn Fn(u64) -> String,
) -> Value {
    let PageParams { page, per_page } = params;
    let last_page = total.div_ceil(per_page).max(1);
    let (from, to) = if data.is_empty() {
        (Value::Null, Value::Null)
    } else {
        let from = (page - 1) * per_page + 1;
        (json!(from), json!(from + data.len() as u64 - 1))
    };
    let prev_page = (page > 1).then_some(page - 1);
    let next_page = (page < last_page).then_some(page + 1);

    let mut meta_links = vec![json!({
        "url": prev_page.map(url_for),
        "label": "&laquo; Previous",
        "page": prev_page,
        "active": false,
    })];
    for slot in window(page, last_page) {
        meta_links.push(match slot {
            Slot::Page(n) => json!({
                "url": url_for(n),
                "label": n.to_string(),
                "page": n,
                "active": n == page,
            }),
            Slot::Dots => json!({ "url": Value::Null, "label": "...", "active": false }),
        });
    }
    meta_links.push(json!({
        "url": next_page.map(url_for),
        "label": "Next &raquo;",
        "page": next_page,
        "active": false,
    }));

    json!({
        "data": data,
        "links": {
            "first": url_for(1),
            "last": url_for(last_page),
            "prev": prev_page.map(url_for),
            "next": next_page.map(url_for),
        },
        "meta": {
            "current_page": page,
            "from": from,
            "last_page": last_page,
            "links": meta_links,
            "path": base_url,
            "per_page": per_page,
            "to": to,
            "total": total,
        },
    })
}

/// Paginator Laravel mentah (`response()->json($query->paginate())`): tanpa pembungkus `meta`,
/// sehingga `current_page`, `links`, `first_page_url` dst. berada di root. Dipakai oleh
/// endpoint yang mengembalikan `LengthAwarePaginator` langsung, bukan API Resource.
pub fn paginate_flat(
    data: Vec<Value>,
    total: u64,
    params: PageParams,
    base_url: &str,
    url_for: &dyn Fn(u64) -> String,
) -> Value {
    let body = paginate_laravel(data, total, params, base_url, url_for);
    let (meta, links) = (&body["meta"], &body["links"]);
    json!({
        "current_page": meta["current_page"],
        "data": body["data"],
        "first_page_url": links["first"],
        "from": meta["from"],
        "last_page": meta["last_page"],
        "last_page_url": links["last"],
        "links": meta["links"],
        "next_page_url": links["next"],
        "path": meta["path"],
        "per_page": meta["per_page"],
        "prev_page_url": links["prev"],
        "to": meta["to"],
        "total": meta["total"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_matches_fixture_for_first_of_25_pages() {
        let labels: Vec<String> = window(1, 25)
            .into_iter()
            .map(|s| match s {
                Slot::Page(n) => n.to_string(),
                Slot::Dots => "...".to_string(),
            })
            .collect();
        assert_eq!(
            labels,
            vec!["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "...", "24", "25"]
        );
    }

    #[test]
    fn small_result_sets_list_every_page() {
        let v = paginate(
            vec![],
            20,
            page_params(&HashMap::new()),
            "http://x/api/kegiatan",
        );
        assert_eq!(v["meta"]["last_page"], 2);
        assert_eq!(v["meta"]["links"].as_array().unwrap().len(), 4);
    }
    #[test]
    fn per_page_is_capped_at_1000() {
        let q = |v: &str| HashMap::from([("per_page".to_string(), v.to_string())]);
        assert_eq!(page_params(&q("1000")).per_page, 1000);
        assert_eq!(page_params(&q("1001")).per_page, 1000);
        assert_eq!(page_params(&q("999999")).per_page, 1000);
        // -1 bukan angka u64 valid di sini: jatuh ke default, mode "semua"
        // ditangani handler masing-masing dengan cap MAX_ALL_ROWS.
        assert_eq!(page_params(&q("-1")).per_page, DEFAULT_PER_PAGE);
        assert_eq!(cap_per_page(50), 50);
    }

    #[test]
    fn limit_is_alias_for_per_page() {
        let q = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>()
        };
        // limit dihormati, termasuk nilai kecil dari temuan pentest.
        assert_eq!(page_params(&q(&[("limit", "1")])).per_page, 1);
        assert_eq!(page_params(&q(&[("limit", "50")])).per_page, 50);
        // Cap maksimum tetap berlaku untuk limit.
        assert_eq!(
            page_params(&q(&[("limit", "999999")])).per_page,
            MAX_PER_PAGE
        );
        // per_page valid menang atas limit; per_page invalid jatuh ke limit.
        assert_eq!(
            page_params(&q(&[("per_page", "20"), ("limit", "1")])).per_page,
            20
        );
        assert_eq!(
            page_params(&q(&[("per_page", "abc"), ("limit", "5")])).per_page,
            5
        );
        // Invalid/0/negatif aman: default.
        for bad in ["0", "-1", "abc", ""] {
            assert_eq!(
                page_params(&q(&[("limit", bad)])).per_page,
                DEFAULT_PER_PAGE
            );
        }
        assert_eq!(per_page_param(&HashMap::new(), 20), 20);
    }
}
