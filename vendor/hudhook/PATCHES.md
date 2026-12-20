# Patched hudhook 0.8.1

This is the published hudhook 0.8.1 crate (crates.io, git sha1 0ed5ab83), MIT licensed (see
`LICENSE`), used by the root `Cargo.toml`'s `[patch.crates-io]`. Only these files are changed, at
the lines marked "5th Echelon patch" (plus a `[lints.rust] non_snake_case = "allow"` at the end of
`Cargo.toml`, because Cargo shows a path dependency's warnings where it hid them for the crates.io
copy):

`src/renderer/backend/dx9.rs`:
- The DirectX 9 vertex buffer was created at `capacity * size_of::<DrawVert>()` (20 bytes a
  vertex) but filled with `CustomVertex` (24 bytes). A frame with between about 83% and 100% of
  the buffer's capacity in vertices overran it, and every such frame failed to render
  (`HRESULT(0x80004005)`), so the overlay vanished while still taking input. It's now sized by
  `size_of::<CustomVertex>()`; the then-unused `DrawVert` import is dropped. The index buffer was
  already sized by the type it's filled with (`DrawIdx`).
- When drawing failed, `?` returned before `StateBackup::restore`, leaving the game's D3D9 device
  state as the overlay set it. The state is now restored on every path after the backup.

`src/hooks/dx11.rs`:
- `check()`: whether the dummy device and swap chain the hook needs can be made, so the caller
  can run without the overlay instead of `ImguiDx11Hooks::new` panicking (mpw, 2026-10-18).
- The dummy device is asked for in four ways in turn (null, null at 11.0 only, WARP, the real
  adapter) with a 64×64 buffer of its own, where upstream asks once for a null device sized by
  the dummy window; some systems refused that (`0x80004005`, `0x80070057`). Which one worked is
  logged when it isn't the first.
- `ImguiDx11Hooks::new` hooks the `Present` that `check()` found, instead of making the dummy
  device a second time and panicking if that one fails (flaky on the systems needing a fallback).
- When rendering fails with `DXGI_ERROR_DEVICE_REMOVED` or `DXGI_ERROR_DEVICE_RESET` (the
  DirectX 11 device is gone for the rest of the session), rendering stops and is said once with
  `warn!`, instead of logging `Render error: ...` on every `Present`. The hook still calls the
  game's `Present` through the trampoline; the device is not recreated. The check is
  `device_lost`, a pure helper unit-tested in the file.
- That warning also names what `ID3D11Device::GetDeviceRemovedReason` says became of the device
  (`DXGI_ERROR_DEVICE_HUNG` for a GPU timeout, a reset, a driver internal error, ...): the failed
  `Present`'s `DXGI_ERROR_DEVICE_REMOVED` is the same for all of them. When the overlay starts
  it logs the adapter the game draws on (`Overlay: DirectX 11 adapter: <name> (vendor ..., device
  ..., N MiB video memory)`), so a player's report names the graphics hardware. Both are only
  log lines; the helpers `removed_reason_name` and `adapter_name` are unit-tested.
- Other render errors (for example a pipeline that stays locked) are logged for the first
  occurrence and then every 600th, so a stuck error can't fill the log at one line per frame.
  The "Could not lock pipeline" message is carried by the error the caller logs; the check is
  `render_error_logged`, unit-tested in the file.

`src/renderer/pipeline.rs`:
- A window with no size (minimised) skips the frame and returns `Ok`, where upstream failed it
  with two logged errors each frame, thousands a second.

The same patched copy is used by 5th Echelon Enhanced (Splinter Cell: Blacklist), where these
fixes were made; Cross-Com's overlay (`client/orbit/src/overlay`) uses it unchanged.

Remove this folder and the patch entry once an upstream release has all of these.
