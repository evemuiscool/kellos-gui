# rust-os: start the GUI with a terminal at the first console login.
# Installed as /disk/etc/profile.d/gui.sh by tools/install-rustos.sh; rust-os's
# /etc/profile sources it. A key pressed within 2 s stays on the console. In the GUI
# Ctrl+Alt+T opens another terminal, and Ctrl+Alt+Backspace comes back to this shell,
# where `gui` starts it again. Disable: rm /disk/etc/profile.d/gui.sh
gui() { /disk/gui/compositor --exec /disk/gui/term "$@" 2>/tmp/gui.log; echo "gui: exited (log: /tmp/gui.log; \`gui\` starts it again)"; }
if [ -z "$GUI_SOCKET" ] && [ ! -e /tmp/.gui-autostarted ] && [ -x /disk/gui/compositor ]; then
    : > /tmp/.gui-autostarted
    printf 'Starting the GUI in 2 s (press a key to stay on the console)...\n'
    if read -r -s -n 1 -t 2 _; then
        printf 'Staying on the console. `gui` starts it.\n'
    else
        gui
    fi
fi
