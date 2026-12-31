param(
    [int]$TimeoutSecs = 120,
    [string]$ReadyFile = ""
)

$ErrorActionPreference = "Stop"

$code = @'
using System;
using System.Diagnostics;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;

public class BenchStimulusForm : Form
{
    [DllImport("winmm.dll")]
    private static extern uint timeBeginPeriod(uint uPeriod);

    [DllImport("winmm.dll")]
    private static extern uint timeEndPeriod(uint uPeriod);

    private bool _animMode = false;
    private bool _isMagenta = false;
    private long _frameCount = 0;
    private readonly Font _font = new Font("Consolas", 28, FontStyle.Bold);
    private readonly Brush _greenBrush = new SolidBrush(Color.FromArgb(0, 255, 0));
    private readonly Brush _magentaBrush = new SolidBrush(Color.FromArgb(255, 0, 255));
    private readonly Brush _bgBrush = new SolidBrush(Color.FromArgb(32, 32, 32));
    private readonly Brush _barLight = new SolidBrush(Color.FromArgb(240, 240, 240));
    private readonly Brush _barAccent = new SolidBrush(Color.FromArgb(0, 200, 255));

    public BenchStimulusForm()
    {
        FormBorderStyle = FormBorderStyle.None;
        StartPosition = FormStartPosition.Manual;
        Bounds = Screen.PrimaryScreen.Bounds;
        TopMost = true;
        ShowInTaskbar = false;
        DoubleBuffered = true;
        BackColor = Color.FromArgb(32, 32, 32);
        KeyPreview = true;
    }

    protected override void OnKeyDown(KeyEventArgs e)
    {
        if (e.KeyCode == Keys.Escape)
        {
            Close();
        }
        base.OnKeyDown(e);
    }

    private void SyncFromCursor()
    {
        Rectangle b = Screen.PrimaryScreen.Bounds;
        Point p = Cursor.Position;
        double nx = (double)(p.X - b.Left) / Math.Max(1, b.Width - 1);
        double ny = (double)(p.Y - b.Top) / Math.Max(1, b.Height - 1);
        bool nextAnim = ny < 0.35;
        bool nextMag = nx >= 0.50;
        if (nextAnim != _animMode || (!nextAnim && nextMag != _isMagenta))
        {
            _animMode = nextAnim;
            _isMagenta = nextMag;
            Invalidate();
            Update();
        }
    }

    protected override void OnMouseMove(MouseEventArgs e)
    {
        SyncFromCursor();
        base.OnMouseMove(e);
    }

    protected override void OnPaint(PaintEventArgs e)
    {
        Graphics g = e.Graphics;
        int w = ClientSize.Width;
        int h = ClientSize.Height;
        g.FillRectangle(_bgBrush, 0, 0, w, h);

        if (!_animMode)
        {
            int pw = Math.Min(560, w / 2);
            int ph = Math.Min(560, h / 2);
            int px = (w - pw) / 2;
            int py = (h - ph) / 2;
            g.FillRectangle(_isMagenta ? _magentaBrush : _greenBrush, px, py, pw, ph);
            string label = _isMagenta ? "MTP PATCH: MAGENTA (x >= 0.50)" : "MTP PATCH: GREEN (x < 0.50)";
            g.DrawString(label, _font, Brushes.White, 40, 40);
        }
        else
        {
            _frameCount++;
            int barW = 120;
            int x1 = (int)((_frameCount * 24) % Math.Max(1, w - barW));
            int x2 = (int)((w - barW) - ((_frameCount * 16) % Math.Max(1, w - barW)));
            g.FillRectangle(_barLight, x1, 0, barW, h);
            g.FillRectangle(_barAccent, x2, h / 4, barW, h / 2);

            // Moving checkerboard block so frame hash always changes across full screen
            int bx = (int)((_frameCount * 32) % Math.Max(1, w - 240));
            int by = (int)((_frameCount * 18) % Math.Max(1, h - 240));
            g.FillRectangle((_frameCount % 2 == 0) ? _greenBrush : _magentaBrush, bx, by, 240, 240);
            g.DrawString("60Hz ANIM FRAME #" + _frameCount, _font, Brushes.White, 40, 40);
        }
    }

    public static void RunStimulus(int timeoutSecs, string readyFile)
    {
        timeBeginPeriod(1);
        try
        {
            using (var form = new BenchStimulusForm())
            {
                form.Show();
                form.Activate();
                form.SyncFromCursor();
                form.Invalidate();
                form.Update();

                if (!String.IsNullOrEmpty(readyFile))
                {
                    using (var process = Process.GetCurrentProcess())
                    {
                        string marker = "READY " + process.Id + " " + process.StartTime.ToUniversalTime().Ticks;
                        System.IO.File.WriteAllText(readyFile + ".tmp", marker);
                        System.IO.File.Move(readyFile + ".tmp", readyFile);
                    }
                }

                var sw = Stopwatch.StartNew();
                long timeoutMs = (long)timeoutSecs * 1000L;
                double nextFrameMs = 16.6667;

                while (!form.IsDisposed && sw.ElapsedMilliseconds < timeoutMs)
                {
                    Application.DoEvents();
                    if (form.IsDisposed) break;
                    form.SyncFromCursor();

                    if (form._animMode)
                    {
                        double nowMs = sw.Elapsed.TotalMilliseconds;
                        if (nowMs >= nextFrameMs)
                        {
                            form.Invalidate();
                            form.Update();
                            while (nextFrameMs <= nowMs)
                            {
                                nextFrameMs += 16.6667;
                            }
                        }
                        else
                        {
                            int sleepMs = (int)(nextFrameMs - nowMs);
                            if (sleepMs > 1) Thread.Sleep(sleepMs - 1);
                            else Thread.Sleep(0);
                        }
                    }
                    else
                    {
                        nextFrameMs = sw.Elapsed.TotalMilliseconds + 16.6667;
                        Thread.Sleep(2);
                    }
                }
            }
        }
        finally
        {
            timeEndPeriod(1);
        }
    }
}
'@

Add-Type -TypeDefinition $code -ReferencedAssemblies @('System.Windows.Forms', 'System.Drawing')
[BenchStimulusForm]::RunStimulus($TimeoutSecs, $ReadyFile)
