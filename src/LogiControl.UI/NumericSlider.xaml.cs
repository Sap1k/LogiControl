// SPDX-License-Identifier: GPL-3.0-or-later

using System.Globalization;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using KeyEventArgs = System.Windows.Input.KeyEventArgs;
using UserControl = System.Windows.Controls.UserControl;
using Brush = System.Windows.Media.Brush;

namespace LogiControl.UI;

public partial class NumericSlider : UserControl
{
    public static readonly DependencyProperty ValueProperty = DependencyProperty.Register(
        nameof(Value), typeof(int), typeof(NumericSlider),
        new FrameworkPropertyMetadata(0, FrameworkPropertyMetadataOptions.BindsTwoWayByDefault, OnValueChanged));
    public static readonly DependencyProperty MinimumProperty = DependencyProperty.Register(
        nameof(Minimum), typeof(int), typeof(NumericSlider), new PropertyMetadata(0));
    public static readonly DependencyProperty MaximumProperty = DependencyProperty.Register(
        nameof(Maximum), typeof(int), typeof(NumericSlider), new PropertyMetadata(100));
    public static readonly DependencyProperty StepProperty = DependencyProperty.Register(
        nameof(Step), typeof(int), typeof(NumericSlider), new PropertyMetadata(1));
    public static readonly DependencyProperty SuffixProperty = DependencyProperty.Register(
        nameof(Suffix), typeof(string), typeof(NumericSlider), new PropertyMetadata(string.Empty));

    public NumericSlider()
    {
        InitializeComponent();
        Loaded += (_, _) => ShowValue();
    }

    public int Value { get => (int)GetValue(ValueProperty); set => SetValue(ValueProperty, value); }
    public int Minimum { get => (int)GetValue(MinimumProperty); set => SetValue(MinimumProperty, value); }
    public int Maximum { get => (int)GetValue(MaximumProperty); set => SetValue(MaximumProperty, value); }
    public int Step { get => (int)GetValue(StepProperty); set => SetValue(StepProperty, value); }
    public string Suffix { get => (string)GetValue(SuffixProperty); set => SetValue(SuffixProperty, value); }

    private static void OnValueChanged(DependencyObject sender, DependencyPropertyChangedEventArgs e)
    {
        var control = (NumericSlider)sender;
        if (!control.ValueText.IsKeyboardFocusWithin)
        {
            control.ShowValue();
        }
        control.ClearError();
    }

    private void AdjustWithMouseWheel(object sender, MouseWheelEventArgs e)
    {
        if (e.Delta == 0 || Keyboard.Modifiers != ModifierKeys.None)
        {
            return;
        }

        Value = Math.Clamp(Value + Math.Sign(e.Delta) * Math.Max(1, Step), Minimum, Maximum);
        ShowValue();
        e.Handled = true;
    }

    private void CommitText(object sender, KeyboardFocusChangedEventArgs e) => TryCommitText();

    private void HandleTextKey(object sender, KeyEventArgs e)
    {
        if (e.Key == Key.Enter)
        {
            _ = TryCommitText();
            e.Handled = true;
        }
        else if (e.Key == Key.Escape)
        {
            ShowValue();
            ClearError();
            e.Handled = true;
        }
    }

    private bool TryCommitText()
    {
        string text = ValueText.Text.Trim();
        if (!string.IsNullOrEmpty(Suffix) && text.EndsWith(Suffix, StringComparison.CurrentCulture))
        {
            text = text[..^Suffix.Length].TrimEnd();
        }

        if (!int.TryParse(text, NumberStyles.Integer, CultureInfo.CurrentCulture, out int value) ||
            value < Minimum || value > Maximum)
        {
            ValueText.BorderBrush = (Brush)FindResource("DangerBrush");
            ValueText.ToolTip = $"Enter a whole number from {Minimum} to {Maximum}.";
            return false;
        }

        Value = value;
        ShowValue();
        ClearError();
        return true;
    }

    private void ShowValue() => ValueText.Text = Value.ToString(CultureInfo.CurrentCulture);

    private void ClearError()
    {
        if (ValueText is null)
        {
            return;
        }

        ValueText.ClearValue(Border.BorderBrushProperty);
        ValueText.ToolTip = null;
    }
}
