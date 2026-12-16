# ALXR Android Client

## Quest Pro + Touch Pro Wi-Fi Lag / 160 MHz Downgrade Workaround

On Quest Pro (Horizon OS / Android 14, Broadcom BCM4389) connected to a 5 GHz UNII-1 (channels 36–48) 160 MHz AP, exiting and restarting ALXR can leave the headset's STA link stuck at 80 MHz while the AP still transmits 160 MHz frames — causing severe packet loss, ~95% airtime utilization, and multi-second stalls until headset Wi-Fi is toggled off/on.

This occurs when Meta's `ControllerManagement` (`CMSHeadset`) switches the Touch Pro Wi-Fi Direct (`p2p-wlan0-0`) group between 2.4 GHz ch 11 and 5 GHz ch 36 (80 MHz) via `P2P_ECSA` on every `WIFI_MODE_FULL_LOW_LATENCY` lock release/re-acquire. Meta's `P2pChannelManager` disables this UNII-1 P2P switch for `{BE, FI, GB, DE, IE, IT, ES, PL, SE}`, so APs advertising another ETSI country code (for example Virgin Media Hub 5 advertising `NL`) trigger the switch.

### ADB workaround (requires root)

Force the Quest Pro's Wi-Fi country code to `GB` (or another matching ETSI country in the list above, e.g. `DE`/`BE`) so Touch Pro P2P stays pinned on 2.4 GHz ch 11:

```sh
adb shell "su -c 'cmd wifi force-country-code enabled GB'"
```

The Wi-Fi service accepts `force-country-code` only from root: without `su` it fails with `SecurityException: Uid 2000 does not have access to force-country-code wifi command`. With Magisk, allow **Shell** in the Superuser tab first (`adb root` is not available on production firmware). Without root, use the router-side alternatives below.

- **Check current country code** (no root needed):
  ```sh
  adb shell cmd wifi get-country-code
  ```
- **Revert to default:**
  ```sh
  adb shell "su -c 'cmd wifi force-country-code disabled'"
  ```
- **Persistence:** Survives sleep/wake and Wi-Fi toggles, but **resets on a full headset reboot** — re-run the command after rebooting the headset.
- **Note:** If applied while the headset is awake and P2P is already on 5 GHz (5180 MHz), one transition back to 2462 MHz (launching ALXR once or sleeping/waking the headset) will pin P2P on 2462 MHz from then on.

### Permanent router-side alternatives (no ADB or root needed)

- Configure the router's 5 GHz channel width to **80 MHz** (from association) instead of 160 MHz, so no 160 ↔ 80 MHz mismatch can occur.
- Use a **6 GHz** (Wi-Fi 6E) AP: Quest Pro keeps Touch Pro P2P on 2.4 GHz ch 11 unconditionally on 6 GHz links in all countries.
- Use an AP/router configured with a country code in `{BE, FI, GB, DE, IE, IT, ES, PL, SE}` on UNII-1 (channels 36–48).
