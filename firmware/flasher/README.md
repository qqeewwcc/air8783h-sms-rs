# Air8783H G1 v0.2.0 firmware flasher

This archive contains the PC-side flasher for the `g1-bridge-0.2.0` reduced
LuatOS application firmware. It is independent from the desktop release.

## Use

1. Close **Air8783H SMS** and all `luatos-cli` windows.
2. Keep the module connected by USB.
3. Extract the whole ZIP and run `flash-g1.cmd` in PowerShell. Type `FLASH`
   when prompted only after reading the warning.
4. Open the installed desktop app. On a fresh Windows account/PC it discovers
   the VUART and pairs automatically (an already paired module gets a new
   random token; the previous PC loses send access until re-paired).

The flasher uses the original factory SOC as the bootloader/base and writes the
reduced G1 script partition. It does not touch the desktop SMS database.
The G1 firmware:

- keeps local SMS receiving, heartbeat and the FSKV receive cache;
- removes legacy public MQTT/SIP/AirCloud modules;
- exposes authenticated local VUART commands for GSM-7/UCS2 single and
  automatically cascaded SMS, delivery reports and durable event state;
- never auto-retries a send. `G1REPAIR` is the explicit re-pair maintenance
  command and invalidates the prior host token.

## Important

- This is an experimental, unsigned, local-USB firmware prototype, not a
  production-certified secure element. Pairing protects a local host from
  replay/impersonation, but anyone with physical USB access can explicitly
  re-pair/reset the token using the maintenance command.
- Only short-ASCII legacy G0 firmware is not included: old public broker
  credentials and unrelated vendor modules must not be redistributed.
- Keep your own backup of the original firmware/SOC for rollback. This package
  cannot safely promise a G0 image for every hardware revision.
- Real SMS is billed by the carrier per submitted part. Long Unicode messages
  are split automatically and may cost multiple SMS parts.
- `tools/luatos-cli.exe`, the factory SOC and the two vendor support Lua files
  are third-party LuatOS/AirM2M components. Their original terms apply; they
  are bundled unmodified for convenience. The G1 application code is at
  `firmware/g1-v0.2.0`.
