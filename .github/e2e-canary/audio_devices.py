"""Lists PortAudio host APIs and devices; WASAPI's count is the Windows endpoint count apps see."""

import sys

label = sys.argv[1] if len(sys.argv) > 1 else "now"
try:
    import sounddevice
except Exception as error:  # PortAudio fails to initialise when the audio engine is down.
    print(f"{label}-wasapi-devices=error({type(error).__name__}: {error})")
    raise SystemExit(0)

apis = sounddevice.query_hostapis()
for api in apis:
    print(f"{label} hostapi '{api['name']}' devices={len(api['devices'])}")
wasapi = next((api for api in apis if "WASAPI" in api["name"]), None)
print(f"{label}-wasapi-devices={len(wasapi['devices']) if wasapi else 0}")
for device in sounddevice.query_devices():
    print(
        f"  {label} device '{device['name']}' in={device['max_input_channels']} "
        f"out={device['max_output_channels']} api={apis[device['hostapi']]['name']}"
    )
