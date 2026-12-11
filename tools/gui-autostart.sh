# rust-os: start the GUI with a terminal at the first console login.
# Installed as /disk/etc/profile.d/gui.sh by tools/install-rustos.sh; rust-os's
# /etc/profile sources it. It starts at once, with no countdown. In the GUI Ctrl+Alt+T
# opens another terminal, and Ctrl+Alt+Backspace comes back to this console shell,
# where `gui` starts it again. Disable: rm /disk/etc/profile.d/gui.sh
gui() { /disk/gui/compositor --exec /disk/gui/term "$@" 2>/tmp/gui.log; echo "gui: exited (log: /tmp/gui.log; \`gui\` starts it again)"; }
if [ -z "$GUI_SOCKET" ] && [ ! -e /tmp/.gui-autostarted ] && [ -x /disk/gui/compositor ]; then
    : > /tmp/.gui-autostarted
    gui
fi
