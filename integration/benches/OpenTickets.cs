#:property PublishAot=false
// Run with the .NET 10 SDK: dotnet run --file integration/benches/OpenTickets.cs -c Release
using System.Diagnostics;
using System.Runtime.CompilerServices;

if (args.Contains("--plan-reuse"))
{
    PlanReuse();
    return;
}

if (args.Contains("--hit-positions"))
{
    HitPositions();
    return;
}

foreach (int n in new[] { 100, 100_000 })
{
    var tickets = Tickets(n);
    int repeats = n == 100 ? 10_000 : 20;
    long expected = Loop(tickets);
    Console.WriteLine($"{n} tickets, expected {expected}");
    Measure("C# checked foreach", repeats, expected, () => Loop(tickets));
    Measure("LINQ Where + Sum", repeats, expected, () => tickets.Where(static t => t.Open).Sum(static t => t.Points));
    long threshold = 8;
    long compoundTotal = 0, compoundCount = 0;
    foreach (var t in tickets) if (t.Open && t.Points >= threshold) {
        compoundTotal = checked(compoundTotal + t.Points);
        compoundCount++;
    }
    Measure("LINQ compound filter and sum", repeats, compoundTotal,
        () => tickets.Where(t => t.Open && t.Points >= threshold).Sum(static t => t.Points));
    Measure("LINQ compound filter and count", repeats, compoundCount,
        () => tickets.Count(t => t.Open && t.Points >= threshold));
    Measure("C# foreach, first row matches", 100_000, 1, () => {
        foreach (var t in tickets) if (t.Open) return 1;
        return 0;
    });
    Measure("C# foreach, no negative points", repeats, 0, () => {
        foreach (var t in tickets) if (t.Points < 0) return 1;
        return 0;
    });
    Measure("LINQ Any, no negative points", repeats, 0, () => tickets.Any(static t => t.Points < 0) ? 1 : 0);
    Measure("LINQ Any, first row matches", 100_000, 1, () => tickets.Any(static t => t.Open) ? 1 : 0);
}

static List<Ticket> Tickets(int n)
{
    var tickets = new List<Ticket>(n);
    for (int i = 0; i < n; i++) tickets.Add(new(i * 7 % 17, i * 17 % 31 < 16));
    return tickets;
}

static void PlanReuse()
{
    var tickets = Tickets(100_000);
    long threshold = 0;
    Func<Ticket, bool> below = t => t.Points < threshold;
    var filtered = tickets.Where(below);
    foreach (var (name, firstPoints, expected, repeats) in new[] { ("first", -1L, 1L, 100_000), ("miss", 0L, 0L, 100) })
    {
        tickets[0] = tickets[0] with { Points = firstPoints };
        Console.WriteLine($"Search {name}");
        Measure("LINQ Any(predicate)", repeats, expected, () => tickets.Any(below) ? 1 : 0);
        Measure("LINQ Where(predicate).Any()", repeats, expected, () => tickets.Where(below).Any() ? 1 : 0);
        Measure("LINQ saved Where.Any()", repeats, expected, () => filtered.Any() ? 1 : 0);
    }

    Console.WriteLine("Sum open");
    var open = tickets.Where(static t => t.Open);
    Measure("C# checked foreach", 50, 412_899, () => Loop(tickets));
    Measure("LINQ Where + Sum", 50, 412_899, () => tickets.Where(static t => t.Open).Sum(static t => t.Points));
    Measure("LINQ saved Where + Sum", 50, 412_899, () => open.Sum(static t => t.Points));
}

static void HitPositions()
{
    const int n = 100_000;
    var tickets = Enumerable.Repeat(new Ticket(1, false), n).ToList();
    long threshold = 0;
    Func<Ticket, bool> below = t => t.Points < threshold;
    foreach (var (name, hit) in new (string, int?)[] { ("first", 0), ("middle", n / 2), ("last", n - 1), ("miss", null) })
    {
        if (hit is int i) tickets[i] = new Ticket(-1, false);
        Console.WriteLine($"Hit position {name}");
        int repeats = hit == 0 ? 10_000 : 100;
        long expected = hit.HasValue ? 1 : 0;
        Measure("LINQ Any(predicate)", repeats, expected, () => tickets.Any(below) ? 1 : 0);
        Measure("LINQ Where(predicate).Any()", repeats, expected, () => tickets.Where(below).Any() ? 1 : 0);
        if (hit is int j) tickets[j] = new Ticket(1, false);
    }
}

[MethodImpl(MethodImplOptions.NoInlining)]
static long Loop(List<Ticket> tickets)
{
    long total = 0;
    foreach (var t in tickets) if (t.Open) total = checked(total + t.Points);
    return total;
}

static void Measure(string label, int repeats, long expected, Func<long> run)
{
    long warm = Stopwatch.GetTimestamp();
    while (Stopwatch.GetElapsedTime(warm).TotalSeconds < 1.0)
        if (run() != expected) throw new InvalidOperationException();
    var samples = new double[7];
    for (int trial = 0; trial < 9; trial++)
    {
        var start = Stopwatch.GetTimestamp();
        for (int i = 0; i < repeats; i++) if (run() != expected) throw new InvalidOperationException();
        if (trial >= 2) samples[trial - 2] = Stopwatch.GetElapsedTime(start).TotalMicroseconds / repeats;
    }
    Array.Sort(samples);
    Console.WriteLine($"{label}: {samples[3]:F4} us (median of 7 batches)");
}

readonly record struct Ticket(long Points, bool Open);
