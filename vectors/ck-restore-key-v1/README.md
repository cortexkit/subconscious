# Restore key CLI samples

`answers.json` has example invocations and their exact replies for
[`ck restore` key input](../../docs/ck-json.md#restore-keys). Each case gives the
arguments after `ck restore`, the standard input, the expected line, and the
exit code. The stand-in vault helper's reply is part of the test data, not an
interface for apps. The input uses invented words and is not a recovery key.

A string is the exact text to pipe. For the input checks, `pad_words_to_bytes`
adds spaces to the sample words to reach the given size, `append_byte` adds a
raw byte to the words, and `terminal` connects standard input to a terminal.
The wrong-key and other-key cases show the difference between mistyped words
and a valid key for something else. An earlier-key refusal may name the public
ID of the wanted key.
