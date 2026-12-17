# The dashboard half of docs/img/demo.gif; tools/demo/gif.sh runs it beside bot.tape.
Output "{{OUT}}/dashboard.mp4"
Set Shell "bash"
Set FontSize 13
Set Width 1400
Set Height 760
Set Padding 10
Set Theme "Builtin Dark"
Set TypingSpeed 0
Hide
Type "cd tools/json-render-tui && clear && SB_COINS=BTC npm start --silent"
Enter
Sleep 1.5s
Show
Sleep 18s
