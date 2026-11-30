// A borderless test window; does not change display mode or launch a game.
using System;
using System.IO;
using System.Drawing;
using System.Windows.Forms;
using System.Runtime.InteropServices;

class GameDesktopFixture : Form {
  [DllImport("user32.dll")] static extern bool SetProcessDpiAwarenessContext(IntPtr value);
  readonly string directory;
  string previous = "";
  readonly Timer timer = new Timer();

  GameDesktopFixture(string output) {
    directory = output;
    Text = "GlazeWM game desktop verification";
    ClientSize = new Size(720, 420);
    BackColor = Color.FromArgb(22, 30, 42);
    Controls.Add(new Label { Text = "GlazeWM: kontrolowane okno testowe\nTo nie jest gra.",
      ForeColor = Color.White, AutoSize = true, Location = new Point(32, 32),
      Font = new Font("Segoe UI", 18) });
    Shown += (sender, args) => File.WriteAllText(Path.Combine(directory, "handle.txt"), Handle.ToInt64().ToString());
    timer.Interval = 100;
    timer.Tick += (sender, args) => {
      string commandPath = Path.Combine(directory, "command.txt");
      if (!File.Exists(commandPath)) return;
      string command = File.ReadAllText(commandPath).Trim();
      if (command == previous) return;
      previous = command;
      if (command == "close") { Close(); return; }
      if (command == "fullscreen") {
        WindowState = FormWindowState.Normal;
        FormBorderStyle = FormBorderStyle.None;
        Bounds = Screen.FromControl(this).Bounds;
        Activate();
      }
    };
    timer.Start();
  }

  [STAThread] static void Main(string[] args) {
    SetProcessDpiAwarenessContext(new IntPtr(-4));
    Application.EnableVisualStyles();
    Application.Run(new GameDesktopFixture(args[0]));
  }
}
