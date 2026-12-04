A text editor built with a custom input mechanism ,depending on low level terminal primitives.This implementation takes advantage of a piece tree , a combination of piece table and red black tree for efficient operations on the piece descriptors.The time complexity of most operations for a piece tree is O(logn). Also cursor movement was implemented to ensure scrolling works well and cursor movement is at the right location.
To run it ensure you have rust installed,you can build it using cargo build to have a binary to run.
The cursor movement is unicode aware and moves according to widths of unicode characters.Also offset calculation is utf8 aware and moves to the correct offsets for correct insertion,deletion,undo and redo.

Added syntax highligting for rust
added some basic vim motions like hjkl for arrow movements,u for undoing,dd for deleting and yy for copying a line,and p for pasting in normal mode.

added some visual mode copying and pasting.y to copy highlighted portions and arrow movements to expand selection.