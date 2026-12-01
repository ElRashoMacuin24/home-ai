# Terminal sounds

The three palettes synthesize original relay, key, seek, teletype, wake, alert, and handoff cues. Amber pairs a soft relay click with descending tones. Green has a lower pitch and rougher texture. Cyan has a higher pitch and lighter texture. The visual theme can select the palette by name and scale its gain.

`CueBank::new` renders mono PCM at the device rate before playback. A wake cue lasts 31 ms. Other cues range from 12 ms to 104 ms. The default wake peak is 0.0352 full scale. The bank suppresses cues when speech is queued or playing. It returns a borrowed slice, so cue selection requires no synthesis, allocation, or clock lookup.

```json
{
  "palette": "amber",
  "volume": 0.16,
  "quiet_hours": { "start": "22:00", "end": "07:00" }
}
```

Quiet hours use the Windows local clock. The start time is included and the end time is excluded. Set `quiet_hours` to `null` to disable the schedule, or set `volume` to `0` to mute all cues. In a configured quiet schedule, unavailable local time leaves the cue muted.
