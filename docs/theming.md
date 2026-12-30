# Dynamic theming (Noctalia, Matugen, custom `colors.toml`)

When **Appearance** is set to **Follow system**, Overlook reads colors from the first matching desktop theme file, enforces WCAG contrast (`>= 4.5:1` for text, `>= 3.0:1` for control borders), and projects the palette onto all windows and controls.

## Theme file discovery order

1. `$OVERLOOK_CONFIG_DIR/colors.toml` (defaults to `~/.config/overlook/colors.toml`)
2. Omarchy: `~/.local/state/omarchy/current/theme/colors.toml` or `~/.config/omarchy/current/theme/colors.toml`
3. Noctalia: `~/.config/noctalia/colors.json`, `~/.cache/noctalia/colors.json`, or `~/.local/state/noctalia/colors.json`

Overlook watches these paths while visible under **Follow system** and reloads automatically when they change. You can also trigger an immediate reload from hooks:

```bash
overlook --reload-theme
```

## Noctalia

### Automatic (zero config)

Both flat Noctalia v4 `colors.json` (`mSurface`, `mOnSurface`, `mPrimary`, ...) and nested Noctalia v5 palette JSON (`{ "dark": { ... }, "light": { ... } }`) are supported directly when present in one of the Noctalia paths above.

### Noctalia v5 user template (recommended for wallpaper themes)

Add a user template in `~/.config/noctalia/config.toml` (or another `*.toml` in `~/.config/noctalia/`):

```toml
[theme.templates.user.overlook]
input_path  = "$XDG_CONFIG_HOME/noctalia/templates/overlook.toml"
output_path = "$XDG_CONFIG_HOME/overlook/colors.toml"
post_hook   = "overlook --reload-theme"
```

Create `~/.config/noctalia/templates/overlook.toml`:

```toml
name = "Noctalia"
mode = "{{ mode }}"
surface = "{{ colors.surface.default.hex }}"
on_surface = "{{ colors.on_surface.default.hex }}"
primary = "{{ colors.primary.default.hex }}"
on_primary = "{{ colors.on_primary.default.hex }}"
surface_container_lowest = "{{ colors.surface_container_lowest.default.hex }}"
surface_container = "{{ colors.surface_container.default.hex }}"
surface_variant = "{{ colors.surface_variant.default.hex }}"
on_surface_variant = "{{ colors.on_surface_variant.default.hex }}"
primary_container = "{{ colors.primary_container.default.hex }}"
on_primary_container = "{{ colors.on_primary_container.default.hex }}"
outline_variant = "{{ colors.outline_variant.default.hex }}"
secondary = "{{ colors.secondary.default.hex }}"
tertiary = "{{ colors.tertiary.default.hex }}"
error = "{{ colors.error.default.hex }}"
```

## Matugen

Add to `~/.config/matugen/config.toml`:

```toml
[templates.overlook]
input_path  = "~/.config/matugen/templates/overlook.toml"
output_path = "~/.config/overlook/colors.toml"
post_hook   = "overlook --reload-theme"
```

Create `~/.config/matugen/templates/overlook.toml`:

```toml
name = "Matugen"
mode = "{{ mode }}"
surface = "{{ colors.surface.default.hex }}"
on_surface = "{{ colors.on_surface.default.hex }}"
primary = "{{ colors.primary.default.hex }}"
on_primary = "{{ colors.on_primary.default.hex }}"
surface_container_lowest = "{{ colors.surface_container_lowest.default.hex }}"
surface_container = "{{ colors.surface_container.default.hex }}"
surface_variant = "{{ colors.surface_variant.default.hex }}"
on_surface_variant = "{{ colors.on_surface_variant.default.hex }}"
primary_container = "{{ colors.primary_container.default.hex }}"
on_primary_container = "{{ colors.on_primary_container.default.hex }}"
outline_variant = "{{ colors.outline_variant.default.hex }}"
secondary = "{{ colors.secondary.default.hex }}"
tertiary = "{{ colors.tertiary.default.hex }}"
error = "{{ colors.error.default.hex }}"
```

## Supported `colors.toml` keys

Hex values accept `#RGB`, `#RGBA`, `#RRGGBB`, and `#RRGGBBAA` (alpha is ignored). Both double and single quotes are accepted, and `#` comment lines are ignored.

Only surface, foreground, and accent are required; all other keys fall back to derived blends.

| Role | Accepted keys (in priority order) |
| --- | --- |
| Display name | `name` |
| Mode (`"light"` / `"dark"`) | `mode` (otherwise inferred from luminance) |
| Surface (required) | `background`, `surface` |
| Foreground (required) | `foreground`, `on_surface`, `on_background` |
| Accent (required) | `accent`, `primary`, `blue` |
| Text on accent | `on_accent`, `on_primary` |
| Frame / sidebar | `dark_background`, `surface_container_lowest`, `surface_dim` |
| Raised / hover / chip | `lighter_background`, `surface_variant`, `surface_container`, `surface_container_high` |
| Selection | `selection`, `primary_container`, `selection_background` |
| Selection text | `bright_foreground`, `on_primary_container` |
| Muted text / control border | `dark_foreground`, `on_surface_variant` |
| Divider | `muted`, `outline_variant`, `outline` |
| Success | `green`, `success` |
| Warning | `yellow`, `warning`, `secondary` |
| Error | `red`, `error` |
| Brand accent | `orange`, `tertiary`, `yellow` |
| Label plum | `magenta`, `tertiary` |
| Label amber | `yellow`, `secondary` |
