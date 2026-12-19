# Wallset

Wallset is a small Windows 11 wallpaper manager written in Rust with a Slint UI. It can assign a picture, solid color, or independently timed folder slideshow to each connected monitor individually.

> Wallset has been developed with substantial assistance from generative AI tools. All submitted code is reviewed and maintained by the project author.

## Features

![Wallset main window](./docs/wallset.png)

- Independent picture, color, and slideshow configuration per physical monitor
- Slideshow ordering by newest date added or a no-repeat randomized deck, with custom intervals
- Optional per-monitor slideshow crossfades for timed advances and Next
- Shared Fill, Fit, Stretch, Center, or Tile positioning
- Monitor hot-plug detection with saved configuration restoration
- Optional launch at Windows sign-in
- No registry wallpaper hacks: monitor wallpapers are applied through `IDesktopWallpaper`

## Slideshows

Choose a folder, an order, and an interval for each monitor. Enable **Crossfade** and enter a duration from 0.2 to 5.0 seconds to blend images on timed advances and when using **Next now** or the tray command. Crossfade is off by default and respects the Windows animation setting. Applying a slideshow and restoring it at startup or reconnect switches wallpapers immediately. Wallset draws the blend in a temporary window behind the desktop icons and switches directly if Explorer cannot host that window.

## Build and run

Install the stable Rust toolchain on Windows, then run:

```powershell
cargo run
```

For an optimized executable:

```powershell
cargo build --release
```

The executable is written to `target\release\wallset.exe`.

## Data locations

- Configuration: `%APPDATA%\Wallset\config\config.json`
- Generated color wallpapers: `%LOCALAPPDATA%\Wallset\cache\colors`

Wallset keeps configurations for disconnected monitors and reapplies them when Windows reports the same stable monitor device path again. Missing files and folders remain configured but are reported as unavailable rather than silently discarded.

## Development checks

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Maintainers publish Windows releases from semantic-version tags on `main`; see [Releasing Wallset](./RELEASING.md).

## Slint attribution

<img src="./docs/MadeWithSlint-logo-whitebg.png" style="width:120px; height:auto; margin-bottom:8px;">

Wallset is built with [Slint](https://slint.dev/) and uses Slint under the [Slint Royalty-free Desktop, Mobile, and Web Applications License](https://slint.dev/terms-and-conditions#royalty-free). The distributed application includes Slint's required attribution in its About dialog.

This choice applies to the Slint framework; Wallset's own code remains MIT-licensed. The Slint terms must be re-checked for the locked version before publishing a binary release. See [third-party licensing and asset provenance](./docs/licensing.md) for the release audit process.

## License

Wallset is available under the [MIT License](./LICENSE). Contributions are licensed on the same terms; see [CONTRIBUTING.md](./CONTRIBUTING.md).
