FROM debian:trixie-slim AS driver
# GB10 shares system RAM. Older drivers try to allocate discrete GPU memory.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates gcc libc6-dev meson ninja-build pkg-config libegl-dev libva-dev libdrm-dev libffmpeg-nvenc-dev
ADD --checksum=sha256:f977c789945a2fde4d6b01e3bc526bcf9d4d5e49715a2de1f7ee5994b634229e \
    https://codeload.github.com/elFarto/nvidia-vaapi-driver/tar.gz/c599fb8790d0bdaadf4f695bd52be6ce61962af9 /driver.tar.gz
RUN mkdir /src && cd /src && tar -xzf /driver.tar.gz --strip-components=1 \
 && meson setup build && ninja -C build \
 && cp build/nvidia_drv_video.so /driver.so

FROM debian:trixie-slim
ENV NVIDIA_DRIVER_CAPABILITIES=compute,utility,graphics,video
RUN sed -i 's/Components: main$/Components: main contrib non-free/' /etc/apt/sources.list.d/debian.sources \
 && apt-get update \
 && apt-get install -y --no-install-recommends chromium weston libva2 vainfo ffmpeg nodejs npm ca-certificates libegl1 libgles2 python3 python-is-python3 python3-venv \
 && npm install --prefix /opt/fleet --ignore-scripts --no-audit --no-fund playwright-core@1.58.2 @playwright/cli@0.1.25 \
 && python3 -m venv /opt/venv && /opt/venv/bin/pip install --no-cache-dir playwright==1.58.0 \
 && echo '{"browser":{"browserName":"chromium","launchOptions":{"executablePath":"/opt/fleet/bin/chromium"}}}' > /opt/fleet/cli.json \
 && rm -rf /var/lib/apt/lists/*
COPY --from=driver /driver.so /usr/lib/aarch64-linux-gnu/dri/nvidia_drv_video.so
COPY --chmod=755 chromium.sh /opt/fleet/bin/chromium
COPY browser.cjs /opt/fleet/browser.cjs
ENV PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH=/opt/fleet/bin/chromium \
    NODE_PATH=/opt/fleet/node_modules \
    PLAYWRIGHT_MCP_CONFIG=/opt/fleet/cli.json \
    PATH=/opt/fleet/bin:/opt/fleet/node_modules/.bin:/opt/venv/bin:$PATH
# The Spark router starts jobs with bash -lc, which resets PATH.
RUN echo 'export PATH=/opt/fleet/bin:/opt/fleet/node_modules/.bin:/opt/venv/bin:$PATH' > /etc/profile.d/fleet-browser.sh
