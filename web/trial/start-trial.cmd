@echo off
rem The web trial on this machine: builds the prompt core, starts the page at
rem http://localhost:8766 and opens it in Edge. It talks to the PRODUCTION relay, so the relay's
rem WEB_TRIAL secret must be on (or noverify) first. Close this window to stop the page.
cd /d "%~dp0..\.."
cd web\prompt-core
cargo build --release --target wasm32-unknown-unknown || goto :fail
cd ..\..
rem Edge a few seconds later, once the page server is up.
start "" cmd /c "timeout /t 4 >nul & start msedge http://localhost:8766/?lang=zh"
call npx vite --config web/trial/vite.config.ts
goto :eof
:fail
echo Build failed.
pause
