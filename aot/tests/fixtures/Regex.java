// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.Arrays;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.regex.PatternSyntaxException;

// java.util.regex from real java.base: split, matching, groups, replacement,
// quantifiers, classes, flags and syntax errors.
public class Regex {
    public static void main(String[] args) {
        System.out.println(Arrays.toString("a,b,,c,".split(",")));
        System.out.println(Arrays.toString("one  two\tthree".split("\\s+")));
        System.out.println(Arrays.toString("x1y22z333".split("\\d+", 2)));
        System.out.println("2024-01-15".matches("\\d{4}-\\d{2}-\\d{2}"));
        System.out.println("hello world".replaceAll("o(.)", "0$1"));
        System.out.println("aaa".replaceFirst("a*?", "-"));

        Pattern date = Pattern.compile("(?<year>\\d{4})-(?<month>\\d{2})-(\\d{2})");
        Matcher m = date.matcher("from 2023-12-31 to 2024-02-29.");
        while (m.find()) {
            System.out.println(m.group() + " " + m.group("year") + " " + m.group(3) + " @" + m.start() + "-" + m.end());
        }

        Pattern words = Pattern.compile("\\b([a-z]+)\\b", Pattern.CASE_INSENSITIVE);
        Matcher w = words.matcher("The Quick brown FOX");
        StringBuilder sb = new StringBuilder();
        while (w.find()) {
            w.appendReplacement(sb, "<" + w.group(1).length() + ">");
        }
        w.appendTail(sb);
        System.out.println(sb);

        System.out.println(Pattern.matches("[a-c]+[^x-z]?(foo|bar)*", "abcabqfoobar"));
        System.out.println(Pattern.compile("^\\w+@\\w+\\.com$").matcher("me@example.com").matches());
        System.out.println(Pattern.compile("(a|ab)(c|bcd)(d*)").matcher("abcd").lookingAt());
        System.out.println(Pattern.compile("x*").matcher("").matches());
        System.out.println(Pattern.quote("1+1=2") + " " + Matcher.quoteReplacement("$5"));
        System.out.println("tab\there".replaceAll("\\t", " -> "));
        System.out.println("Größe ΑΒΓ abc".replaceAll("\\p{Lu}", "_") + " "
                + "a1b2".replaceAll("\\p{Alpha}", "") + " " + "xΩy".matches("x\\p{IsGreek}y")
                + " " + "Ab".matches("\\p{javaUpperCase}\\p{javaLowerCase}"));

        try {
            Pattern.compile("(unclosed");
        } catch (PatternSyntaxException e) {
            System.out.println(e.getDescription() + " at " + e.getIndex());
        }
    }
}
