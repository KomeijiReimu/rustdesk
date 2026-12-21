import 'dart:math' as math;

import 'package:flutter/gestures.dart' show EagerGestureRecognizer;
import 'package:flutter/material.dart';
import 'package:provider/provider.dart';

import '../../common.dart';
import '../../consts.dart';
import '../../models/model.dart';
import '../../models/platform_model.dart';

enum _Mode { compact, standard, detailed }

Widget? qualityMonitorButton(
    String? actionId, GlobalKey<MobileQualityMonitorState> key) {
  if (!isMobile || actionId != kShortcutActionToggleQualityMonitor) return null;
  return IconButton(
    tooltip: translate('Quality monitor'),
    icon: const Icon(Icons.tune),
    onPressed: () => key.currentState?.adjust(),
  );
}

class _Options {
  static const _key = 'mobile-quality-monitor';
  _Mode mode = _Mode.compact;
  int opacity = 35;
  // Fractions of the available travel, not of the entire display. Null is Auto.
  final positions = <Orientation, Offset?>{};

  _Options();

  _Options.load() {
    final fields = bind.getLocalFlutterOption(k: _key).split(',');
    if (fields.length != 6) return;
    mode = _Mode.values.asNameMap()[fields.first] ?? _Mode.compact;
    opacity = (int.tryParse(fields[1]) ?? 35).clamp(0, 100);
    for (final orientation in Orientation.values) {
      final i = 2 + orientation.index * 2;
      final x = double.tryParse(fields[i]);
      final y = double.tryParse(fields[i + 1]);
      if (x != null && y != null && x >= 0 && x <= 1 && y >= 0 && y <= 1) {
        positions[orientation] = Offset(x, y);
      }
    }
  }

  Future<void> save() => bind.setLocalFlutterOption(
      k: _key,
      v: [
        mode.name,
        opacity,
        for (final orientation in Orientation.values) ...[
          positions[orientation]?.dx ?? '',
          positions[orientation]?.dy ?? '',
        ],
      ].join(','));
}

class MobileQualityMonitor extends StatefulWidget {
  const MobileQualityMonitor({super.key, required this.ffi, this.canvasHeight});
  final FFI ffi;
  final double? canvasHeight;

  // A pinned key bar can be visible without a keyboard inset. Reserve its
  // actual height only in the overlay; the canvas keeps its full gesture area.
  static Widget belowKeyHelp(
      Widget tools, GlobalKey<MobileQualityMonitorState> key, FFI ffi) {
    return LayoutBuilder(
        builder: (context, bounds) => Column(children: [
              ConstrainedBox(constraints: bounds.loosen(), child: tools),
              Expanded(
                  child: MobileQualityMonitor(
                      key: key, ffi: ffi, canvasHeight: bounds.maxHeight)),
            ]));
  }

  @override
  MobileQualityMonitorState createState() => MobileQualityMonitorState();
}

class MobileQualityMonitorState extends State<MobileQualityMonitor> {
  late _Options _options = _Options.load();

  Future<void> adjust() async {
    var draft = _Options.load();
    final ffi = widget.ffi;
    await ffi.dialogManager.show((update, close, _) {
      return CustomAlertDialog(
        title: Text(translate('Quality monitor')),
        contentBoxConstraints: const BoxConstraints(maxWidth: 380),
        content: ListenableBuilder(
          listenable: ffi.qualityMonitorModel,
          builder: (context, _) => _Editor(draft, ffi.qualityMonitorModel),
        ),
        actions: [
          TextButton(
            onPressed: () => update(() => draft = _Options()),
            child: Text(translate('Restore default')),
          ),
          TextButton(onPressed: close, child: Text(translate('Cancel'))),
          TextButton(
            onPressed: () async {
              await draft.save();
              if (mounted) setState(() => _options = draft);
              close();
            },
            child: Text(translate('Apply')),
          ),
        ],
        onCancel: close,
      );
    }, backDismiss: true, clickMaskDismiss: true);
  }

  @override
  Widget build(BuildContext context) {
    final ffi = widget.ffi;
    final model = ffi.qualityMonitorModel;
    return IgnorePointer(
      child: ListenableBuilder(
        listenable: model,
        builder: (context, _) {
          if (!model.show) return const SizedBox.shrink();
          final scaler = MediaQuery.textScalerOf(context);
          return _MonitorLayout(
            ffi: ffi,
            canvasHeight: widget.canvasHeight,
            options: _options,
            labels: [
              _labels(model, _options.mode, scaler),
              if (_options.mode != _Mode.compact)
                _labels(model, _Mode.compact, scaler),
            ],
          );
        },
      ),
    );
  }
}

typedef _Labels = ({_Label rows, _Label column});

String _compactSpeed(String speed) {
  // Native samples use kB/s, with 1024 bytes per kB.
  final match = RegExp(r'^(\d+(?:\.\d+)?)\s*([kKMG]?B/s)$').firstMatch(speed);
  if (match == null) return speed;
  final amount = double.parse(match[1]!);
  final unit = match[2]!;
  if ((unit == 'kB/s' || unit == 'KB/s') && amount >= 1024) {
    return '${(amount / 1024).toStringAsFixed(1)} MB/s';
  }
  return '${match[1]} $unit';
}

_Labels _compactLabels(QualityMonitorModel model, TextScaler scaler) {
  final data = model.data;
  final speed = data.speed;
  final fields = [
    '${data.fps ?? '-'} FPS',
    '${data.delay ?? '-'} ms',
    if (speed != null && speed.isNotEmpty) _compactSpeed(speed),
  ];
  final connection = model.connectionLabels;
  if (connection != null && connection.isNotEmpty) {
    final peer = model.parent.target?.ffiModel;
    final lan = peer?.cachedPeerData.routes.isNotEmpty == true &&
        model.currentRoute?.label == 'LAN direct';
    final kind = lan
        ? connection.first
        : translate(peer?.direct == false ? 'Relay' : 'Direct');
    fields.add([if (connection.length > 1) connection.last, kind].join(' '));
  }

  // Break only between readings. A long transport may need a line of its own.
  _Label split(int at) => _Label([
        fields.take(at).join(' · '),
        fields.skip(at).join(' · '),
      ].join('\n'), scaler);
  var wrapped = split(fields.length == 2 ? 1 : 2);
  if (fields.length == 4) {
    final byRoute = split(3);
    if (byRoute.size.width < wrapped.size.width) wrapped = byRoute;
  }
  return (rows: _Label(fields.join(' · '), scaler), column: wrapped);
}

_Labels _labels(
    QualityMonitorModel model, _Mode mode, TextScaler scaler) {
  if (mode == _Mode.compact) return _compactLabels(model, scaler);
  final data = model.data;
  final connection = model.connectionLabels ?? const <String>[];
  List<String> readings(Map<String, String> values) => [
        for (final item in values.entries) '${translate(item.key)} ${item.value}',
      ];
  final network = readings(model.tcpRtt);
  final peaks = mode == _Mode.detailed ? readings(model.framePeaks) : <String>[];
  final app = network.isNotEmpty || peaks.isNotEmpty ? '${translate('App delay')} ' : '';
  final fields = [
    '${data.fps ?? '-'} FPS',
    '$app${data.delay ?? '-'} ms',
    data.speed ?? '-',
  ];
  final video = [
    if (mode == _Mode.detailed) ...[
      '${translate('Target Bitrate')} ${data.targetBitrate ?? '-'} kb',
      data.codecFormat ?? '-',
      data.chroma ?? '-',
    ],
  ];
  final peakLabel = peaks.isNotEmpty ? translate('Peak') : null;
  return (
    rows: _Label([
      fields.join(' · '),
      ...network,
      if (video.isNotEmpty) video.join(' · '),
      if (peakLabel != null) peakLabel,
      for (var i = 0; i < peaks.length; i += 2)
        peaks.skip(i).take(2).join(' · '),
      if (connection.isNotEmpty) connection.join(' · '),
    ].join('\n'), scaler),
    column: _Label([
      ...fields,
      ...network,
      ...video,
      if (peakLabel != null) peakLabel,
      ...peaks,
      ...connection,
    ].join('\n'), scaler),
  );
}

class _Label {
  static const _style = TextStyle(
    inherit: false,
    color: Colors.white,
    fontSize: 12,
    height: 1.35,
    fontWeight: FontWeight.w600,
    shadows: [Shadow(color: Colors.black, blurRadius: 3, offset: Offset(0, 1))],
  );
  static const _padding = EdgeInsets.symmetric(horizontal: 7, vertical: 4);
  final String text;
  late final Size size;

  _Label(this.text, TextScaler scaler) {
    final painter = TextPainter(
      text: TextSpan(text: text, style: _style),
      textDirection: TextDirection.ltr,
      textScaler: scaler,
    )..layout();
    size = Size(painter.width.ceilToDouble() + _padding.horizontal,
        painter.height.ceilToDouble() + _padding.vertical);
    painter.dispose();
  }

  bool fits(Rect area) =>
      size.width <= area.width && size.height <= area.height;

  double scaleFor(Rect area, {double maxWidth = double.infinity}) => math.min(
      1.0,
      math.min(math.min(maxWidth, area.width) / size.width,
          area.height / size.height));

  Rect place(Rect area, Offset position, {double maxWidth = double.infinity}) {
    final box = size * scaleFor(area, maxWidth: maxWidth);
    final dx = area.width - box.width;
    final dy = area.height - box.height;
    final x = math.min(8.0, dx / 2);
    final y = math.min(8.0, dy / 2);
    return Offset(area.left + x + (dx - x * 2) * position.dx,
            area.top + y + (dy - y * 2) * position.dy) &
        box;
  }

  Widget build(Rect rect, int opacity) => Positioned.fromRect(
        rect: rect,
        child: DecoratedBox(
          decoration: BoxDecoration(
            color: Colors.black.withOpacity(opacity / 100),
            borderRadius: BorderRadius.circular(7),
          ),
          child: FittedBox(
            fit: BoxFit.scaleDown,
            child: Padding(
              padding: _padding,
              child: Text(text,
                  style: _style,
                  softWrap: false,
                  textAlign: TextAlign.center,
                  textDirection: TextDirection.ltr),
            ),
          ),
        ),
      );
}

_Label _fitCompact(_Labels labels, Rect area) =>
    labels.rows.scaleFor(area) >= labels.column.scaleFor(area)
        ? labels.rows
        : labels.column;

const _topRight = Offset(1, 0);

class _MonitorLayout extends StatelessWidget {
  const _MonitorLayout(
      {required this.ffi,
      required this.canvasHeight,
      required this.options,
      required this.labels});

  final FFI ffi;
  final double? canvasHeight;
  final _Options options;
  final List<_Labels> labels;

  @override
  Widget build(BuildContext context) {
    // Only the frame dimensions matter, not the individual video frames.
    final imageSize = context.select<ImageModel, Size?>((model) {
      final image = model.image;
      return image == null
          ? null
          : Size(image.width.toDouble(), image.height.toDouble());
    });
    final canvas = Provider.of<CanvasModel>(context);
    final adjust = canvas.getAdjustY();
    var scale = canvas.scale;
    if (ffi.connType != ConnType.viewCamera && ffi.ffiModel.isPeerLinux) {
      final displays = ffi.ffiModel.pi.getCurDisplays();
      if (displays.isNotEmpty) scale /= displays.first.scale;
    }
    // ImagePainter truncates the image-space origin before scaling it back.
    Rect? video;
    if (imageSize != null &&
        !imageSize.isEmpty &&
        scale.isFinite &&
        scale > 0) {
      final origin = Offset(canvas.x, canvas.y + adjust) / scale;
      if (origin.isFinite) {
        video =
            Offset(origin.dx.truncateToDouble(), origin.dy.truncateToDouble()) *
                    scale &
                (imageSize * scale);
      }
    }
    final position = options.positions[MediaQuery.orientationOf(context)];
    return LayoutBuilder(builder: (context, bounds) {
      final bar = (canvasHeight ?? bounds.maxHeight) - bounds.maxHeight;
      final area = Rect.fromLTRB(
          0, math.max(0, adjust - bar), bounds.maxWidth, bounds.maxHeight);
      if (area.isEmpty) return const SizedBox.shrink();
      return Stack(
          children: [_place(area, video?.shift(Offset(0, -bar)), position)]);
    });
  }

  Widget _place(Rect area, Rect? video, Offset? position) {
    if (position == null && video != null && video.overlaps(area)) {
      final visible = video.intersect(area);
      final horizontal = [
        Rect.fromLTRB(area.left, area.top, area.right, visible.top),
        Rect.fromLTRB(area.left, visible.bottom, area.right, area.bottom),
      ];
      final vertical = [
        Rect.fromLTRB(visible.right, area.top, area.right, area.bottom),
        Rect.fromLTRB(area.left, area.top, visible.left, area.bottom),
      ];
      for (final (i, pair) in labels.indexed) {
        // The last choice is always compact, including the Auto fallback.
        for (final strip in [...horizontal, ...vertical]) {
          final label = i == labels.length - 1
              ? _fitCompact(pair, strip)
              : horizontal.contains(strip) ? pair.rows : pair.column;
          if (label.fits(strip)) {
            return label.build(label.place(strip, _topRight), options.opacity);
          }
        }
      }
    }
    final (:rows, :column) = labels.first;
    final label = position == null || options.mode == _Mode.compact
        ? _fitCompact(labels.last, area)
        : !rows.fits(area) && column.fits(area) ? column : rows;
    return label.build(
        label.place(area, position ?? _topRight), options.opacity);
  }
}

class _Editor extends StatefulWidget {
  const _Editor(this.options, this.model);
  final _Options options;
  final QualityMonitorModel model;

  @override
  State<_Editor> createState() => _EditorState();
}

class _EditorState extends State<_Editor> {
  @override
  Widget build(BuildContext context) {
    final options = widget.options;
    final orientation = MediaQuery.orientationOf(context);
    final position = options.positions[orientation];
    void move(Offset? point) =>
        setState(() => options.positions[orientation] = point);
    final labels = _labels(widget.model, options.mode,
        MediaQuery.textScalerOf(context));
    final theme = Theme.of(context);
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        SizedBox(
          width: double.maxFinite,
          height: 134,
          child: DecoratedBox(
            decoration: BoxDecoration(
              borderRadius: BorderRadius.circular(10),
              gradient: const LinearGradient(
                begin: Alignment.topLeft,
                end: Alignment.bottomRight,
                colors: [Color(0xff254363), Color(0xff81b8bc)],
              ),
            ),
            child: LayoutBuilder(builder: (context, bounds) {
              final area = Offset.zero & bounds.biggest;
              final preview = Rect.fromLTWH(0, 0, area.width * .75, area.height);
              final label = options.mode == _Mode.compact
                  ? _fitCompact(labels, preview)
                  : labels.rows;
              final rect = label.place(area, position ?? _topRight,
                  maxWidth: preview.width);
              // Keep vertical drags in the preview when the dialog scrolls.
              return RawGestureDetector(
                gestures: {
                  EagerGestureRecognizer: GestureRecognizerFactoryWithHandlers<
                          EagerGestureRecognizer>(
                      EagerGestureRecognizer.new, (_) {}),
                },
                child: Listener(
                  behavior: HitTestBehavior.opaque,
                  onPointerMove: (event) {
                    final p = options.positions[orientation] ?? _topRight;
                    final dx = event.delta.dx /
                        math.max(1, area.width - rect.width - 16);
                    final dy = event.delta.dy /
                        math.max(1, area.height - rect.height - 16);
                    move(Offset(
                        (p.dx + dx).clamp(0, 1), (p.dy + dy).clamp(0, 1)));
                  },
                  child: Stack(children: [label.build(rect, options.opacity)]),
                ),
              );
            }),
          ),
        ),
        const SizedBox(height: 8),
        Text(translate('Drag to change position.'),
            style: theme.textTheme.bodySmall),
        Wrap(
          alignment: WrapAlignment.spaceBetween,
          crossAxisAlignment: WrapCrossAlignment.center,
          children: [
            ChoiceChip(
              label: Text(translate('Auto')),
              selected: position == null,
              showCheckmark: false,
              onSelected: (_) => move(null),
            ),
            for (final (point, name, icon) in const [
              (Offset.zero, 'Top left', Icons.north_west),
              (_topRight, 'Top right', Icons.north_east),
              (Offset(0, 1), 'Bottom left', Icons.south_west),
              (Offset(1, 1), 'Bottom right', Icons.south_east),
            ])
              IconButton(
                tooltip: translate(name),
                visualDensity: VisualDensity.compact,
                icon: Icon(icon, size: 20),
                color: position == point ? theme.colorScheme.primary : null,
                onPressed: () => move(point),
              ),
          ],
        ),
        const SizedBox(height: 12),
        Wrap(
          spacing: 6,
          children: [
            for (final (mode, name) in const [
              (_Mode.compact, 'Compact'),
              (_Mode.standard, 'Standard'),
              (_Mode.detailed, 'Detailed'),
            ])
              ChoiceChip(
                label: Text(translate(name)),
                showCheckmark: false,
                selected: options.mode == mode,
                onSelected: (_) => setState(() => options.mode = mode),
              ),
          ],
        ),
        if (position == null && options.mode != _Mode.compact)
          Text(translate('Auto uses compact mode when space is limited.'),
              style: theme.textTheme.bodySmall),
        const SizedBox(height: 8),
        Text('${translate('Background opacity')}: ${options.opacity}%'),
        Slider(
          value: options.opacity.toDouble(),
          max: 100,
          divisions: 100,
          label: '${options.opacity}%',
          onChanged: (value) => setState(() => options.opacity = value.round()),
        ),
      ],
    );
  }
}
