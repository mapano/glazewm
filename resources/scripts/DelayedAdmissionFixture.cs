// Integration fixture: becomes eligible WITHOUT creating/showing another HWND.
using System;
using System.IO;
using System.Drawing;
using System.Windows.Forms;
using System.Runtime.InteropServices;

class DelayedAdmissionFixture : Form {
  [DllImport("user32.dll")] static extern int GetWindowLong(IntPtr hwnd, int index);
  [DllImport("user32.dll")] static extern int SetWindowLong(IntPtr hwnd, int index, int value);
  readonly string directory;
  readonly Timer timer = new Timer();
  bool eligible;
  protected override bool ShowWithoutActivation { get { return true; } }
  protected override CreateParams CreateParams {
    get { var value = base.CreateParams; value.ExStyle |= 0x80; return value; }
  }
  DelayedAdmissionFixture(string output) {
    directory = output;
    Text = "GlazeWM delayed window admission verification";
    ClientSize = new Size(480, 200);
    Shown += (sender, args) => File.WriteAllText(Path.Combine(directory, "handle.txt"), Handle.ToInt64().ToString());
    timer.Interval = 100;
    timer.Tick += (sender, args) => {
      var path = Path.Combine(directory, "command.txt");
      if (!File.Exists(path)) return;
      var command = File.ReadAllText(path).Trim();
      if (command == "close") { Close(); return; }
      if (command == "admit" && !eligible) {
        // No ShowWindow, Activate, HWND recreation or position change.
        SetWindowLong(Handle, -20, GetWindowLong(Handle, -20) & ~0x80);
        eligible = true;
        File.WriteAllText(Path.Combine(directory, "eligible.txt"), Handle.ToInt64().ToString());
      }
    };
    timer.Start();
  }
  [STAThread] static void Main(string[] args) {
    Application.EnableVisualStyles();
    Application.Run(new DelayedAdmissionFixture(args[0]));
  }
}
