# Mermaid Preview Smoke

Open the Markdown preview with **Ctrl+Shift+V** (or the book toolbar button).
The diagrams below run through Merman and GPUI's SVG rasterizer; no browser is
involved.

## 1. Flowchart

```mermaid
flowchart LR
  A[开始 Start] --> B{OK?}
  B -->|Yes| C[Done]
  B -->|No| D[Retry]
  D --> B
```

## 2. Sequence

```mermaid
sequenceDiagram
  participant A as 客户端
  participant B as 服务端
  A->>B: 请求
  B-->>A: 响应
```

## 3. Class

```mermaid
classDiagram
  Animal <|-- Duck
  Animal : +int age
  Animal : +String gender
  Animal: +isMammal()
  class Duck{
    +String beakColor
    +swim()
    +quack()
  }
```

## 4. State

```mermaid
stateDiagram-v2
  [*] --> Still
  Still --> Moving
  Moving --> Still
  Moving --> Crash
  Crash --> [*]
```

## 5. ER

```mermaid
erDiagram
  CUSTOMER ||--o{ ORDER : places
  CUSTOMER {
    string name
    string custNumber
  }
  ORDER ||--|{ LINE-ITEM : contains
  ORDER {
    int orderNumber
  }
```

## 6. Gantt

```mermaid
gantt
  title A Gantt Diagram
  dateFormat YYYY-MM-DD
  section Section
  A task :a1, 2014-01-01, 30d
  Another :after a1, 20d
```

## 7. Pie

```mermaid
pie title Pets adopted by volunteers
  "Dogs" : 386
  "Cats" : 85
  "Rats" : 15
```

## 8. Mindmap

```mermaid
mindmap
  root((mindmap))
    Origins
      Long history
    Research
      On effectiveness
    Tools
```

## 9. Journey

```mermaid
journey
  title My working day
  section Go to work
    Make tea: 5: Me
    Go upstairs: 3: Me
  section Go home
    Go downstairs: 5: Me
```

## 10. Git graph

```mermaid
gitGraph
  commit
  branch develop
  checkout develop
  commit id:"abc"
  checkout main
  merge develop
```

## 11. Quadrant

```mermaid
quadrantChart
  title Reach and engagement
  x-axis Low Reach --> High Reach
  y-axis Low Engagement --> High Engagement
  quadrant-1 We should expand
  Campaign A: [0.3, 0.6]
  Campaign B: [0.45, 0.23]
```

## 12. XY chart

```mermaid
xychart-beta
  title Sales
  x-axis [jan, feb, mar]
  y-axis 0 --> 100
  bar [20, 50, 80]
  line [10, 40, 70]
```

## 13. Timeline

```mermaid
timeline
  title History
  2002 : LinkedIn
  2004 : Facebook
  2006 : Twitter
```

## 14. Error fallback

This one intentionally has invalid syntax; it should keep the source visible
with a Mermaid error instead of breaking the preview.

```mermaid
flowchart LR
  A[broken
```
