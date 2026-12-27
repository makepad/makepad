## TextInput
The standard text input form element.

### Attributes
- blink_speed (float)
- blink_timeout (float) - seconds after the last input until the caret stops blinking, or 0 for never
- empty_text (String)
- is_password (bool)
- is_read_only (bool)
- is_multiline (bool) - whether the text input supports multiple lines
- input_mode (InputMode: Text, Ascii, Url, Numeric, Tel, Email, Decimal, Search) - keyboard type for mobile
- autocapitalize (AutoCapitalize: None, Words, Sentences, AllCharacters) - autocapitalization behavior
- autocorrect (AutoCorrect: Default, Enabled, Disabled) - autocorrection behavior
- return_key_type (ReturnKeyType: Default, Go, Search, Send, Done) - return key appearance
- label_align (Align)
- text (String)

### Styling Attributes
#### draw_bg
- border_radius (float)
- border_size (float)
- color_dither (float)
- color (Color)
- color_hover (Color)
- color_focus (Color)
- color_down (Color)
- color_empty (Color)
- color_disabled (Color)
- color_1 (Color), color_2 (Color)
- color_1_hover (Color), color_2_hover (Color)
- color_1_focus (Color), color_2_focus (Color)
- color_1_down (Color), color_2_down (Color)
- color_1_empty (Color), color_2_empty (Color)
- color_1_disabled (Color), color_2_disabled (Color)
- border_color_1 (Color)
- border_color_1_hover (Color)
- border_color_1_focus (Color)
- border_color_1_down (Color)
- border_color_1_empty (Color)
- border_color_1_disabled (Color)
- border_color_2 (Color)
- border_color_2_hover (Color)
- border_color_2_focus (Color)
- border_color_2_down (Color)
- border_color_2_empty (Color)
- border_color_2_disabled (Color)

#### draw_text
- color (Color)
- color_hover (Color)
- color_focus (Color)
- color_down (Color)
- color_disabled (Color)
- color_empty (Color)
- color_empty_hover (Color)
- color_empty_focus (Color)
- text_style
    - font_size (float)
    - line_spacing (float)
    - font_family (FontFamilyId)

#### draw_selection
- border_radius (float)
- color (Color)
- color_hover (Color)
- color_focus (Color)
- color_down (Color)
- color_empty (Color)
- color_disabled (Color)

#### draw_cursor
- border_radius (float)
- color (Color)