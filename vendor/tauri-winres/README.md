# Local tauri-winres patch

This directory vendors **tauri-winres 0.3.7** from
https://github.com/tauri-apps/winres under its MIT license.

The only functional change is in `src/helpers.rs`: apostrophes are left
literal when escaping strings for Windows resource (.rc) files. They are
ordinary characters inside quoted RC strings. The upstream backslash escape
(`\\'`) causes Microsoft `rc.exe` to fail when a Windows project path
contains an apostrophe (for example, a Windows user folder).

A regression test covers a Windows icon path containing an apostrophe.
