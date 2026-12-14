@echo off
rem Web-trial spike: build the prompt core to WebAssembly, serve this folder on
rem localhost (screen sharing and the floating window need a secure origin), open Edge.
cd /d "%~dp0"
cargo build --release --target wasm32-unknown-unknown --manifest-path ..\prompt-core\Cargo.toml || (pause & exit /b 1)
copy /y ..\prompt-core\target\wasm32-unknown-unknown\release\navisual_prompt_core.wasm prompt_core.wasm >nul
start "" msedge "http://localhost:8765/"
echo Serving http://localhost:8765/  - close this window to stop.
python -m http.server 8765 --bind 127.0.0.1
