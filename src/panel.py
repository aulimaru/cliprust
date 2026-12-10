"""Embedded GTK 3 picker. Stdin is a TOML snapshot, stdout is one ID or empty."""

import os
import stat
import sys

try:
    import tomllib
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    gi.require_version("GdkPixbuf", "2.0")
    from gi.repository import Gdk, GdkPixbuf, GLib, Gtk, Pango
except (ImportError, ValueError):
    sys.exit("cliprust panel requires Python 3.11+, PyGObject and GTK 3. "
             "Install the system Python GTK 3 bindings for the python3 on PATH "
             "(on Debian/Ubuntu: python3-gi and gir1.2-gtk-3.0).")


STYLE = b"""
#window { background-color: @theme_bg_color; }
#header { padding: 12px 14px 5px; }
#title { font-size: 1.2em; font-weight: bold; }
#count, #entry-id, #facts, #keys { opacity: 0.72; font-size: 0.92em; }
#input { margin: 2px 14px 12px; padding: 5px 10px; }
#entries, #entry { background-color: @theme_base_color; color: @theme_text_color; }
#entry { padding: 4px 12px; min-height: 30px; }
#entry:hover { background-color: mix(@theme_base_color, @theme_selected_bg_color, 0.12); }
#entry:selected { background-color: @theme_selected_bg_color; color: @theme_selected_fg_color; }
#details { padding: 16px; }
#preview-title { font-weight: bold; }
#preview-text { font-size: 1.07em; }
#keys { padding: 8px 14px; }
#empty-title { font-size: 1.12em; font-weight: bold; }
"""


def named(widget, name):
    widget.set_name(name)
    return widget


def label(text, name, align=0):
    return named(Gtk.Label(label=text, xalign=align), name)


def scroller(widget):
    scroll = Gtk.ScrolledWindow()
    scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
    scroll.add(widget)
    return scroll


def layer_shell(window, settings):
    try:
        gi.require_version("GtkLayerShell", "0.1")
        from gi.repository import GtkLayerShell as layer
    except (ImportError, ValueError):
        return
    if hasattr(layer, "is_supported") and layer.is_supported():
        layer.init_for_window(window)
        layer.set_namespace(window, "cliprust-panel")
        layer.set_layer(window, layer.Layer.OVERLAY)
        # Layer surfaces use the minimum size request when choosing their
        # initial geometry. Gtk.Window.set_default_size alone is insufficient.
        display = window.get_display()
        monitor = display.get_primary_monitor() or display.get_monitor(0)
        width, height = settings["width"], settings["height"]
        if monitor is not None:
            geometry = monitor.get_geometry()
            width, height = min(width, geometry.width), min(height, geometry.height)
        window.set_size_request(width, height)
        edges = {"top": layer.Edge.TOP, "bottom": layer.Edge.BOTTOM,
                 "left": layer.Edge.LEFT, "right": layer.Edge.RIGHT}
        for side in settings["location"].split("-"):
            if side in edges:
                layer.set_anchor(window, edges[side], True)
        if hasattr(layer, "set_keyboard_mode"):
            layer.set_keyboard_mode(window, layer.KeyboardMode.EXCLUSIVE)
        else:
            layer.set_keyboard_interactivity(window, True)


def open_thumbs(db_path):
    # Pin each ancestor before opening the next. A rename or symlink swap
    # after this walk cannot redirect thumbnail opens outside this directory.
    path = os.path.join(bytes(db_path), b"thumbs")
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = os.open(b"/" if path.startswith(b"/") else b".", flags)
    try:
        for part in path.split(b"/"):
            if part and part != b".":
                child = os.open(part, flags, dir_fd=fd)
                os.close(fd)
                fd = child
        info = os.fstat(fd)
        if info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise PermissionError("thumbnail directory is not private")
        return fd
    except OSError:
        os.close(fd)
        raise


def thumbnail(directory, entry_id, size):
    # cliprust writes at most 256x256 PNGs. Never hand GTK a cached pathname
    # or allow its image loaders to select a format based on arbitrary data.
    if not entry_id.isascii() or not entry_id.isdecimal():
        return None
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    try:
        fd = os.open(f"{entry_id}.png", flags, dir_fd=directory)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_size > 1024 * 1024:
                return None
            with os.fdopen(fd, "rb", closefd=False) as image:
                data = image.read(1024 * 1024 + 1)
        finally:
            os.close(fd)
        if (len(data) > 1024 * 1024 or data[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
                or not all(0 < int.from_bytes(data[p:p+4], "big") <= 256 for p in (16, 20))):
            return None
        loader = GdkPixbuf.PixbufLoader.new_with_type("png")
        loader.write(data)
        loader.close()
        pixbuf = loader.get_pixbuf()
        w, h = pixbuf.get_width(), pixbuf.get_height()
        scale = min(size / max(w, h), 1)
        return pixbuf.scale_simple(max(1, round(w * scale)), max(1, round(h * scale)),
                                   GdkPixbuf.InterpType.BILINEAR)
    except (OSError, GLib.Error):
        return None


class Panel:
    def __init__(self, snapshot, thumbs):
        self.settings = snapshot["panel"]
        self.thumbs = thumbs
        self.result = None
        self.matches = []
        self.rows = []
        self.thumb_idle = None
        self.vertical = None
        self.window = named(Gtk.Window(title="Clipboard history"), "window")
        self.window.set_default_size(self.settings["width"], self.settings["height"])
        self.window.set_position(Gtk.WindowPosition.CENTER)
        layer_shell(self.window, self.settings)
        self.window.connect("destroy", lambda *_: Gtk.main_quit())
        self.window.connect("key-press-event", self.on_key)

        outer = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        self.window.add(outer)
        header = named(Gtk.Box(spacing=9), "header")
        outer.pack_start(header, False, False, 0)
        header.pack_start(Gtk.Image.new_from_icon_name("edit-paste-symbolic", Gtk.IconSize.BUTTON),
                          False, False, 0)
        header.pack_start(label("Clipboard history", "title"), True, True, 0)
        self.count = label("", "count")
        header.pack_start(self.count, False, False, 0)
        close = Gtk.Button.new_from_icon_name("window-close-symbolic", Gtk.IconSize.MENU)
        close.set_relief(Gtk.ReliefStyle.NONE)
        close.set_tooltip_text("Close (Esc)")
        close.connect("clicked", lambda *_: self.window.destroy())
        header.pack_start(close, False, False, 0)

        self.search = named(Gtk.SearchEntry(), "input")
        self.search.set_placeholder_text(self.settings["prompt"])
        self.search.get_accessible().set_name(self.settings["prompt"])
        outer.pack_start(self.search, False, False, 0)
        outer.pack_start(Gtk.Separator(), False, False, 0)
        self.stack = Gtk.Stack()
        outer.pack_start(self.stack, True, True, 0)
        self.panes = Gtk.Paned()
        self.stack.add_named(self.panes, "results")
        self.list = named(Gtk.ListBox(), "entries")
        self.list.set_selection_mode(Gtk.SelectionMode.SINGLE)
        self.list.set_activate_on_single_click(True)
        self.scroll = scroller(self.list)
        self.panes.pack1(self.scroll, True, True)
        self.list.set_focus_vadjustment(self.scroll.get_vadjustment())

        details = named(Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=9), "details")
        details.pack_start(label("Selected preview", "preview-title"), False, False, 0)
        self.facts = label("", "facts")
        details.pack_start(self.facts, False, False, 0)
        details.pack_start(Gtk.Separator(), False, False, 2)
        self.detail_image = Gtk.Image()
        self.detail_image.set_halign(Gtk.Align.START)
        self.detail_image.set_no_show_all(True)
        details.pack_start(self.detail_image, False, False, 0)
        self.preview = label("", "preview-text")
        self.preview.set_line_wrap(True)
        self.preview.set_line_wrap_mode(Pango.WrapMode.WORD_CHAR)
        self.preview.set_width_chars(1)
        details.pack_start(self.preview, False, False, 0)
        self.details_scroll = scroller(details)
        self.panes.pack2(self.details_scroll, True, True)
        self.panes.connect("size-allocate", self.layout)

        empty = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
        empty.set_valign(Gtk.Align.CENTER)
        self.empty_title = label("", "empty-title", 0.5)
        self.empty_hint = label("", "empty-hint", 0.5)
        empty.add(self.empty_title)
        empty.add(self.empty_hint)
        self.stack.add_named(empty, "empty")
        outer.pack_start(Gtk.Separator(), False, False, 0)
        action = "Print ID" if snapshot["print_id"] else "Copy"
        keys = label(f"↑ ↓  Navigate     Enter  {action}     Esc  Close", "keys")
        keys.set_ellipsize(Pango.EllipsizeMode.END)
        outer.pack_start(keys, False, False, 0)

        for item in snapshot["rows"]:
            self.add_row(item)
        self.list.connect("row-selected", self.selected)
        self.list.connect("row-activated", lambda _, row: self.submit(row))
        self.search.connect("changed", self.filter)
        adjustment = self.scroll.get_vadjustment()
        for signal in ("changed", "value-changed"):
            adjustment.connect(signal, self.queue_thumbnails)
        self.window.show_all()
        self.filter()
        self.search.grab_focus()

    def add_row(self, item):
        row = named(Gtk.ListBoxRow(), "entry")
        row.item = item
        row.search_text = item["id"] + " " + item["preview"]
        if self.settings["insensitive"]:
            row.search_text = row.search_text.casefold()
        row.thumb_pending = self.thumbs is not None and item["has_thumbnail"]
        box = Gtk.Box(spacing=10)
        row.add(box)
        icon = "changes-prevent-symbolic" if item.get("privacy") else "text-x-generic-symbolic"
        row.icon = Gtk.Image.new_from_icon_name(icon, Gtk.IconSize.MENU)
        if self.settings["show_images"]:
            size = self.settings["thumbnail_size"]
            row.icon.set_size_request(size, size)
            box.pack_start(row.icon, False, False, 0)
        text = label(item["preview"] or "No cached text", "entry-text")
        text.set_single_line_mode(True)
        text.set_ellipsize(Pango.EllipsizeMode.END)
        box.pack_start(text, True, True, 0)
        box.pack_start(label("#" + item["id"], "entry-id"), False, False, 0)
        self.list.add(row)
        self.rows.append(row)

    def layout(self, _, rect):
        vertical = rect.width < 510
        if vertical != self.vertical:
            self.vertical = vertical
            self.panes.set_orientation(Gtk.Orientation.VERTICAL if vertical else Gtk.Orientation.HORIZONTAL)
            self.panes.set_position(int((rect.height if vertical else rect.width) * 0.57))

    def filter(self, *_):
        query = self.search.get_text()
        if self.settings["insensitive"]:
            query = query.casefold()
        self.matches = [row for row in self.rows if query in row.search_text]
        self.list.set_filter_func(lambda row: query in row.search_text)
        total, count = len(self.rows), len(self.matches)
        self.count.set_text(f"{count} of {total}" if query else f"{total} item" + ("s" if total != 1 else ""))
        if count:
            self.stack.set_visible_child_name("results")
            self.list.select_row(self.matches[0])
            self.scroll.get_vadjustment().set_value(0)
            self.queue_thumbnails()
        else:
            self.empty_title.set_text("No matches" if total else "Clipboard history is empty")
            self.empty_hint.set_text("Try a different search." if total else "Stored entries will appear here.")
            self.stack.set_visible_child_name("empty")

    def queue_thumbnails(self, *_):
        if self.thumbs is not None and self.thumb_idle is None:
            self.thumb_idle = GLib.idle_add(self.visible_thumbnails)

    def visible_thumbnails(self):
        self.thumb_idle = None
        adjustment = self.scroll.get_vadjustment()
        y = int(adjustment.get_value())
        end = y + adjustment.get_page_size()
        while y < end:
            row = self.list.get_row_at_y(y)
            if row is None:
                break
            if row.thumb_pending:
                row.thumb_pending = False
                pixbuf = thumbnail(self.thumbs, row.item["id"], self.settings["thumbnail_size"])
                if pixbuf:
                    row.icon.set_from_pixbuf(pixbuf)
            rect = row.get_allocation()
            y = max(y + 1, rect.y + rect.height)
        return False

    def selected(self, _, row):
        if row is None:
            return
        item = row.item
        size = "Size unknown"
        if "bytes" in item:
            size = f"{item['bytes']:,} byte" + ("s" if item["bytes"] != 1 else "")
        if item.get("privacy") == "length-only":
            size = "Original discarded · Length only"
        elif item.get("privacy") == "redacted":
            size = f"Protected · {size}"
        self.facts.set_text(f"#{item['id']}   ·   {size}")
        self.preview.set_text(item["preview"] or "No cached text")
        pixbuf = None
        if self.thumbs is not None and item["has_thumbnail"]:
            pixbuf = thumbnail(self.thumbs, item["id"], 256)
        self.detail_image.set_from_pixbuf(pixbuf)
        self.detail_image.set_visible(pixbuf is not None)
        self.details_scroll.get_vadjustment().set_value(0)

    def on_key(self, _, event):
        key = event.keyval
        if key == Gdk.KEY_Escape:
            self.window.destroy()
        elif key in (Gdk.KEY_Return, Gdk.KEY_KP_Enter):
            if self.matches:
                self.submit(self.list.get_selected_row())
        elif key in (Gdk.KEY_Up, Gdk.KEY_Down, Gdk.KEY_KP_Up, Gdk.KEY_KP_Down):
            if self.matches:
                current = self.list.get_selected_row()
                step = -1 if key in (Gdk.KEY_Up, Gdk.KEY_KP_Up) else 1
                index = self.matches.index(current) if current in self.matches else 0
                row = self.matches[max(0, min(len(self.matches) - 1, index + step))]
                self.list.select_row(row)
                rect = row.get_allocation()
                self.scroll.get_vadjustment().clamp_page(rect.y, rect.y + rect.height)
        else:
            return False
        return True

    def submit(self, row):
        if row in self.matches:
            self.result = row.item["id"]
            self.window.destroy()


def main():
    if not Gtk.init_check()[0]:
        sys.exit("cliprust panel could not open a GTK display. Run it in a graphical session.")
    snapshot = tomllib.load(sys.stdin.buffer)
    screen = Gdk.Screen.get_default()
    for css, priority in ((STYLE, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION),
                          (snapshot["panel"]["css"].encode(), Gtk.STYLE_PROVIDER_PRIORITY_USER)):
        if css:
            provider = Gtk.CssProvider()
            try:
                provider.load_from_data(css)
            except GLib.Error as error:
                sys.exit(f"cliprust panel GTK CSS: {error.message}")
            Gtk.StyleContext.add_provider_for_screen(screen, provider, priority)
    stylesheet = snapshot.get("stylesheet_path")
    if stylesheet is not None:
        provider = Gtk.CssProvider()
        try:
            provider.load_from_path(os.fsdecode(bytes(stylesheet)))
        except GLib.Error as error:
            sys.exit(f"cliprust panel stylesheet: {error.message}")
        Gtk.StyleContext.add_provider_for_screen(screen, provider, Gtk.STYLE_PROVIDER_PRIORITY_USER)
    thumbs = None
    if hasattr(os, "O_NOFOLLOW") and any(row["has_thumbnail"] for row in snapshot["rows"]):
        try:
            thumbs = open_thumbs(snapshot["db_path"])
        except OSError:
            pass
    try:
        panel = Panel(snapshot, thumbs)
        Gtk.main()
        if panel.result is not None:
            print(panel.result)
    finally:
        if thumbs is not None:
            os.close(thumbs)


if __name__ == "__main__":
    main()
