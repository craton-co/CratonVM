import java.text.DateFormat;
import java.text.DecimalFormat;
import java.text.MessageFormat;
import java.text.NumberFormat;
import java.text.ParseException;
import java.text.SimpleDateFormat;
import java.time.DayOfWeek;
import java.time.Duration;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.Month;
import java.time.ZoneId;
import java.time.ZonedDateTime;
import java.time.format.DateTimeFormatter;
import java.time.format.FormatStyle;
import java.time.format.TextStyle;
import java.time.temporal.ChronoUnit;
import java.util.Calendar;
import java.util.Currency;
import java.util.Date;
import java.util.GregorianCalendar;
import java.util.Locale;
import java.util.TimeZone;

/** Dates, time zones, calendars and locale-dependent formats. */
public class Dates {
    public static void main(String[] args) throws ParseException {
        TimeZone.setDefault(TimeZone.getTimeZone("UTC"));
        Locale.setDefault(Locale.US);
        Date d = new Date(1_700_000_000_000L);
        System.out.println(d);
        SimpleDateFormat f = new SimpleDateFormat("EEE, dd MMM yyyy HH:mm:ss zzz", Locale.US);
        f.setTimeZone(TimeZone.getTimeZone("GMT"));
        System.out.println(f.format(d) + " " + f.parse("Tue, 14 Nov 2023 22:13:20 GMT").equals(d));
        System.out.println(DateFormat.getDateTimeInstance(DateFormat.FULL, DateFormat.SHORT, Locale.US).format(d));
        Calendar c = new GregorianCalendar(2024, Calendar.FEBRUARY, 29);
        c.add(Calendar.YEAR, 1);
        System.out.println(c.get(Calendar.DAY_OF_YEAR) + " " + c.getFirstDayOfWeek() + " "
                + c.getActualMaximum(Calendar.DAY_OF_MONTH));
        ZonedDateTime z = Instant.ofEpochSecond(1_700_000_000L).atZone(ZoneId.of("Europe/Berlin"));
        System.out.println(z + " " + z.plusMonths(6).getOffset());
        System.out.println(z.format(DateTimeFormatter.ofPattern("EEEE d MMMM uuuu, h:mm a VV", Locale.US)));
        System.out.println(z.format(DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM).withLocale(Locale.US)));
        System.out.println(z.format(DateTimeFormatter.RFC_1123_DATE_TIME));
        System.out.println(LocalDate.parse("2024-02-29").plusYears(1) + " "
                + ChronoUnit.DAYS.between(LocalDate.of(2000, 1, 1), LocalDate.of(2024, 1, 1)) + " "
                + Duration.ofSeconds(3725) + " " + LocalDateTime.of(2024, 3, 31, 2, 30).atZone(ZoneId.of("Europe/Berlin")));
        System.out.println(DayOfWeek.MONDAY.getDisplayName(TextStyle.SHORT, Locale.US) + " "
                + Month.MAY.getDisplayName(TextStyle.FULL, Locale.US) + " " + ZoneId.of("America/New_York")
                .getDisplayName(TextStyle.FULL, Locale.US));
        System.out.println(NumberFormat.getCurrencyInstance(Locale.US).format(-1234.5) + " "
                + NumberFormat.getPercentInstance(Locale.US).format(0.256) + " "
                + NumberFormat.getInstance(Locale.US).format(1234567.891) + " "
                + new DecimalFormat("#,##0.00;(#)").format(-9876.543) + " "
                + NumberFormat.getInstance(Locale.US).parse("1,234.5"));
        System.out.println(MessageFormat.format("{0} has {1,number} files on {2,date,yyyy-MM-dd} {3,choice,0#none|1#one}",
                "x", 12345, d, 1));
        System.out.println(Currency.getInstance("EUR").getSymbol(Locale.US) + " " + Locale.GERMANY.getDisplayCountry(Locale.US)
                + " " + Locale.FRENCH.getDisplayLanguage(Locale.US));
    }
}
