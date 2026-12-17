# The terminal half of docs/img/demo.gif: the README's Python snippet, run once.
Output "{{OUT}}/bot.mp4"
Set Shell "bash"
Set FontSize 13
Set Width 1400
Set Height 230
Set Padding 10
Set Theme "Builtin Dark"
Set TypingSpeed 35ms
Hide
Type "cd tools/demo/gif && export PATH={{PYBIN}}:$PATH PS1='$ ' && clear"
Enter
Sleep 1.5s
Show
Sleep 1.5s
Type "cat bot.py"
Enter
Sleep 3s
Type "python bot.py"
Sleep 400ms
Enter
Sleep 12s
