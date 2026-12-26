# syntax=docker/dockerfile:1.7
# Image Rust-only (Fase 4 migrasi Laravel): tanpa PHP. Apache hanya melayani /storage dan
# meneruskan /, /up, dan /api ke binary Rust.

# Stage 1: binary Rust (apiamis-api)
# Versi Rust di-pin agar rilis Rust baru tidak menghanguskan cache dependensi
# dan mengubah hasil build tanpa disadari; naikkan versi ini secara manual.
FROM rust:1.100-bookworm AS rust-build
# mold mempercepat link akhir binary. clang/libclang/g++ diperlukan crate
# compress-pdf (kompres buku kontrak): bindgen untuk HarfBuzz terbundel
# (hb-subset) dan compiler C/C++ untuk mozjpeg + HarfBuzz. Semuanya hanya
# di stage build; mozjpeg/HarfBuzz ter-link statis, tetapi binary tetap
# membutuhkan libstdc++ saat runtime (lihat stage 2).
RUN apt-get update && apt-get install -y --no-install-recommends \
        mold clang libclang-dev g++ \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app/rust
COPY rust/ ./
# Crate ort (scan dokumen) memakai fitur load-dynamic: binary tidak menaut
# library ONNX Runtime saat build, library resmi Microsoft dimuat saat
# runtime (stage 2). Bobot model tidak diunduh: bobot ada di models/ repo
# dan disalin ke image runtime di stage 2.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/rust/target \
    RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo build --release -p api --locked \
    && cp target/release/api /usr/local/bin/apiamis-api

# Stage 2: runtime tanpa PHP
FROM debian:bookworm-slim
# libstdc++6: dibutuhkan binary Rust sejak compress-pdf menarik HarfBuzz (C++).
# tesseract-ocr + tesseract-ocr-ind: binary OCR lokal untuk POST /api/ocr/tesseract
# (jalur cadangan saat VLM mati); data bahasa eng ikut sebagai dependensi
# tesseract-ocr di bookworm, ind dipasang eksplisit untuk mode dokumen.
RUN apt-get update && apt-get install -y --no-install-recommends \
        apache2 ca-certificates libssl3 curl util-linux libstdc++6 \
        tesseract-ocr tesseract-ocr-ind \
    && a2enmod proxy proxy_http headers alias \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /var/www/html
COPY docker/000-rust.conf /etc/apache2/sites-available/000-default.conf
COPY --from=rust-build /usr/local/bin/apiamis-api /usr/local/bin/apiamis-api
# Library ONNX Runtime resmi Microsoft untuk inferensi scan dokumen,
# dimuat dinamis oleh crate ort dari ORT_DYLIB_PATH. Versi harus cocok
# dengan API crate ort yang di-pin (api-31 = ONNX Runtime 1.31) dan
# checksum tarball diverifikasi sebelum diekstrak. Naikkan keduanya
# bersamaan secara manual.
ARG ONNXRUNTIME_VERSION=1.31.0
ARG ONNXRUNTIME_SHA256=cc5c72baf5ae5c8238a6841f0897227be2d02826b9cf98eaf02fdefaeeb03a57
RUN curl -fsSL -o /tmp/onnxruntime.tgz \
        "https://github.com/microsoft/onnxruntime/releases/download/v${ONNXRUNTIME_VERSION}/onnxruntime-linux-x64-${ONNXRUNTIME_VERSION}.tgz" \
    && echo "${ONNXRUNTIME_SHA256}  /tmp/onnxruntime.tgz" | sha256sum -c - \
    && tar xzf /tmp/onnxruntime.tgz -C /tmp \
    && cp -a "/tmp/onnxruntime-linux-x64-${ONNXRUNTIME_VERSION}/lib/libonnxruntime.so"* \
        "/tmp/onnxruntime-linux-x64-${ONNXRUNTIME_VERSION}/lib/libonnxruntime_providers_shared.so" \
        /usr/local/lib/ \
    && ldconfig \
    && rm -rf /tmp/onnxruntime.tgz "/tmp/onnxruntime-linux-x64-${ONNXRUNTIME_VERSION}"
ENV ORT_DYLIB_PATH=/usr/local/lib/libonnxruntime.so
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

# Aset repo yang dibaca binary Rust saat berjalan: template dokumen kontrak, GeoJSON desa,
# dan bobot model scan dokumen. Lokasinya diberikan lewat env, karena path bawaan di kode
# mengacu ke folder sumber saat build.
COPY storage/app/templates /var/www/html/storage/app/templates
COPY resources/geojson /var/www/html/resources/geojson
COPY models /var/www/html/models
ENV KONTRAK_TEMPLATE_DIR=/var/www/html/storage/app/templates \
    VILLAGE_GEOJSON_PATH=/var/www/html/resources/geojson/id3203_cianjur_simplified.geojson \
    SPAM_IMPORT_DIR=/var/www/html/storage/app/temp \
    SCAN_MODEL_PATH=/var/www/html/models/docaligner-lcnet100.onnx

RUN chmod +x /usr/local/bin/docker-entrypoint.sh \
    && mkdir -p /var/www/html/public /var/www/html/storage/app/public /var/www/html/storage/app/temp

# Healthcheck memeriksa API Rust langsung (bukan Apache), supaya container dianggap siap
# hanya bila /api/health di binary Rust menjawab.
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8000/api/health || exit 1

EXPOSE 80
CMD ["/usr/local/bin/docker-entrypoint.sh"]
