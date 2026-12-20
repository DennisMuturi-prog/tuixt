A text editor built with a custom input mechanism ,depending on low level terminal primitives.This implementation takes advantage of a piece tree , a combination of piece table and red black tree for efficient operations on the piece descriptors.The time complexity of most operations for a piece tree is O(logn). Also cursor movement was implemented to ensure scrolling works well and cursor movement is at the right location.
To run it ensure you have rust installed,you can build it using cargo build to have a binary to run.
The cursor movement is unicode aware and moves according to widths of unicode characters.Also offset calculation is utf8 aware and moves to the correct offsets for correct insertion,deletion,undo and redo.

Added syntax highligting for rust
added some basic vim motions like hjkl for arrow movements,u for undoing,dd for deleting and yy for copying a line,and p for pasting in normal mode.

added some visual mode copying and pasting.y to copy highlighted portions and arrow movements to expand selection.

Tabs and workspace features:
- Starting `tuixt` without a file argument opens an init screen with commands to create a file, open an existing file, or quit. Press `<Space>e` there to open the file explorer as a sidebar.
- Open multiple files in tabs. The tab bar shows dirty markers; use `gt` / `gT` to switch to the next/previous tab and `<Space>c` to close the current tab.
- Press `<Space>e` in normal mode to open the file explorer sidebar. Use `j`/`k` to move, `Enter` or `l` to open a file or expand a directory, `h` to collapse/go to the parent directory, and `<Space>e` or `Esc` to close it. Files open in a new tab (or switch to the existing tab if already open).
- Use `gd` in normal mode to jump to the definition of the symbol under the cursor (opening it in a tab if it lives in another file), and `Shift+K` to view documentation/hover information in a popup. While the documentation popup is open, scroll with `j`/`k`, `Up`/`Down`, or `PgUp`/`PgDn`, and close it with `Esc` or `q`.
