# Taskwarrior TUI delivery

After committing a verified app change on Piotr's workstation, run `make install`
from that checkout and confirm the printed source revision includes your commit.
The managed installer builds the committed source and retains changes from the
previous verified build. Newly launched TUI processes use the installed binary.
