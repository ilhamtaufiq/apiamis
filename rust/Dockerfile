# Image produksi backend Rust (APIAMIS). Build context: folder rust/.
# Hanya membangun binary `api`; tidak ada PHP, Composer, atau Node di image ini.
# Catatan: image utama production adalah Dockerfile di akar repo (ada Apache,
# tesseract, template, dan model scan). Image ini tidak membawa bobot model
# scan karena folder models/ ada di luar build context rust/; endpoint scan
# membalas 503 kecuali SCAN_MODEL_PATH diarahkan ke model yang di-mount.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
# Crate ort memakai fitur load-dynamic, jadi build tidak menaut library
# ONNX Runtime; library resmi dimuat saat runtime di stage berikutnya.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release -p api && \
    cp target/release/api /usr/local/bin/apiamis

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl libstdc++6 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/apiamis /usr/local/bin/apiamis
# Library ONNX Runtime resmi Microsoft, versi cocok API crate ort (api-31)
# dan checksum tarball diverifikasi. Samakan dengan Dockerfile akar repo.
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
USER nobody
ENV APP_PORT=8000
EXPOSE 8000
ENTRYPOINT ["/usr/local/bin/apiamis"]
