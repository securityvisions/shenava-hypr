-- Shenava Rizeh v1.6 offline Persian+English dictation keybinds
-- For Omarchy Hyprland Lua config (~/.config/hypr/bindings.lua)

local dictate = os.getenv("HOME") .. "/.local/bin/shenava-dictate"

o.bind("SUPER + ALT + D", "Dictate with Shenava", dictate)
o.bind_hold(
    "SUPER + ALT + SPACE",
    "Dictate Push-to-Talk",
    dictate .. " start",
    "Dictate Push-to-Talk release",
    dictate .. " stop"
)
o.bind("SUPER + ALT + X", "Cancel Shenava dictation", dictate .. " cancel")
o.bind("SUPER + ALT + V", "Re-paste last Shenava dictation", dictate .. " last")
