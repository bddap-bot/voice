# Voice stage

The set is a shallow room viewed straight on. The puppet stands in the visual centre, drawn by a fixed camera, so the figure's feet always sit at 89% of the canvas height and the strip below them is the set's floor.

Except in portrait at 720 CSS pixels wide or below, the stage is three columns: the delegation log on the left, the puppet in the middle, and the display on the right. A dotted grip on the inner edge of each panel resizes it by drag, arrow keys, or double-click to reset; the puppet's column takes the remaining width, and a panel grows until the puppet's column is 200 CSS pixels wide, enough for the minimized card. The canvas is centred on that column and extends behind the panels to the outer edge of the narrower one, so a raised arm is never cut by the canvas edge while there is room beside it; the panels and grips sit in front of it. A thin status line with the session time sits above the canvas, and the canvas ends above a desk strip that holds the credit and the controls card.

In portrait at 720 CSS pixels wide or below, the stage stacks: status line, puppet, display, delegation log, and a dock row for the controls card. A grip above each panel resizes its height, down to 80 CSS pixels and up until the puppet row is 120 CSS pixels tall. Panel sizes are kept per layout in local storage.

Full screen is the top of the same resize: pulling a grip past the panel's largest size makes the panel cover the page. Escape, back, the shrink arrow, or dragging back before letting go returns it to its size; the status line and the controls card hide while a panel is full. Full screen is not saved.

All controls live on one card. Minimized, it shows only Mute mic and the expand button. Expanded, it groups Microphone, Appearance, Conversation, Send to the hub, and Device: two columns on wide screens and a one-column sheet on a narrow portrait viewport (720 CSS pixels or less), every button at least 44 CSS pixels tall. Before a token is saved, the card opens on its own to the token entry.

A figure with a menu of its own adds a Menu button to Appearance. The menu then takes the card's place, at most 40% of the window high so the figure stays in view, laid out as on the VR overlay's control board: toggles, buttons and submenus in pairs, sliders and two-dimensional pads across the full width.

The composition should answer two questions in every rendered frame: does anything sit directly behind the puppet, and does the whole page read as a stage? Headless Chromium projects the feet through the runtime camera and compares the rendered rectangles of the status line, credit, minimized card, panels and grips with the safe rectangle and with each other at phone, landscape, laptop, and TV sizes; every intersection count must be zero, and on laptop and TV the canvas must end above the card and be wider than both panels. The stage reading comes from one continuous room, a pool of light, and functional surfaces that belong to the set.
