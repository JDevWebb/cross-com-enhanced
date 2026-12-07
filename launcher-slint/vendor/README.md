# vendor

`i-slint-backend-winit-1.18.1` is Slint's winit backend, copied from crates.io (under Slint's
royalty-free licence, see its `LICENSES` folder) with two edits:

- `lib.rs`, in `Backend::bind_context`: `SystemParametersInfoForDpi` is looked up at run time
  (user32.dll), with `SystemParametersInfoW` as the fallback. Linked directly, it made the
  launcher refuse to start on Windows 8.1 and older: "The procedure entry point
  SystemParametersInfoForDpi could not be located".
- `Cargo.toml`: the `windows` crate gets the `Win32_System_LibraryLoader` feature, for that lookup.

Remove the copy, and `[patch.crates-io]` in `../Cargo.toml`, when Slint does this itself.
After a Slint update, check `i-slint-backend-winit`'s version still matches the folder's name.
