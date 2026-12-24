-- Shenava Rizeh v1.6 offline Persian+English dictation keybinds
-- For Hyprland 0.57+ Lua config (~/.config/hypr/hyprland.lua)
-- Assumes `mainMod` (e.g. "SUPER") and `hl = require("hypr")` are already defined.

local dictate = os.getenv("HOME") .. "/.local/bin/shenava-dictate"

-- Toggle hands-free dictation (press once to record, press again to transcribe & paste)
hl.bind(mainMod .. " + ALT + D", hl.dsp.exec_cmd(dictate))

-- Push-to-talk (hold to record, release to transcribe & paste)
hl.bind(mainMod .. " + ALT + SPACE", hl.dsp.exec_cmd(dictate .. " start"))
hl.bind(mainMod .. " + ALT + SPACE", hl.dsp.exec_cmd(dictate .. " stop"), { release = true })

-- Cancel active recording
hl.bind(mainMod .. " + ALT + X", hl.dsp.exec_cmd(dictate .. " cancel"))

-- Re-paste last transcript
hl.bind(mainMod .. " + ALT + V", hl.dsp.exec_cmd(dictate .. " last"))
